use crate::agent::status::CompactAgentStatus;
use crate::config::MultiAgentMessageDelivery;
use codex_protocol::openai_models::ModelPreset;
use codex_tools::JsonSchema;
use codex_tools::ResponsesApiNamespace;
use codex_tools::ResponsesApiNamespaceTool;
use codex_tools::ResponsesApiTool;
use codex_tools::ToolSpec;
use serde_json::Value;
use serde_json::json;
use std::collections::BTreeMap;

pub const MULTI_AGENT_V1_NAMESPACE: &str = "multi_agent_v1";
pub(crate) const MAX_AGENT_MESSAGE_PAYLOAD_BYTES: usize = 8 * 1024;
pub(crate) const MULTI_AGENT_V1_NAMESPACE_DESCRIPTION: &str = "Tools for communicating with, spawning, and managing sub-agents. Targets accept ref, nickname (Main is case-insensitive), or full UUID; prefer spawn_agent's ref.";

const SPAWN_AGENT_MODEL_PRECEDENCE_GUIDANCE: &str = "Spawn settings resolve from parent, configured subagent defaults, then selected role; explicit model and reasoning override all three.";
const SPAWN_AGENT_MODEL_CATALOG_GUIDANCE: &str =
    "Pick model overrides from the latest <model_catalog> listing.";
const SPAWN_AGENT_MODEL_OVERRIDE_GUIDANCE: &str = "Use explicit `model` or `reasoning_effort` only when explicitly requested by the user, applicable `AGENTS.md` instructions, or skill instructions; otherwise omit them so role/configured defaults apply.";
const SPAWN_AGENT_TYPE_OVERRIDE_DESCRIPTION_V1: &str =
    "Agent type override for the new agent. Omit to use `default`.";
const SPAWN_AGENT_MODEL_OVERRIDE_DESCRIPTION: &str =
    "Model override for the new agent. Overrides selected role and configured defaults.";
const SPAWN_AGENT_REASONING_OVERRIDE_DESCRIPTION: &str = "Reasoning override for the resolved child model. Overrides selected role and configured defaults; an explicit model without this field uses that model's catalog default.";
const SPAWN_AGENT_SERVICE_TIER_OVERRIDE_DESCRIPTION: &str = "Service tier override for this agent. Use `default` or a tier supported by its model. Omit unless explicitly requested.";
const RESPONSE_OBSERVATION_DESCRIPTION: &str = "Optional target-turn handling. When omitted, sending to an ancestor installs no reply subscription; other targets use passive final delivery. Explicit flags apply in either direction. c: receive first commentary reply, such as acknowledgement or task interpretation. f: receive final reply automatically; continue parallel work or finish current turn instead of wait_agent. q: queue input as a separate target turn and deliver its final reply in your next turn instead of steering current work; idle turns start immediately. x: keep final reply presentation-only. Flags accept any order and repetitions. Count f and x and cancel them pairwise: equal counts mean passive final delivery, more f means wake, and more x means presentation-only. c and q are idempotent presence flags.";
const RESPONSE_OBSERVATION_REFERENCE_DESCRIPTION: &str =
    "Same explicit flags as send_input.w. Omit for passive final delivery.";
const MAX_MODEL_OVERRIDES_IN_SPAWN_AGENT_DESCRIPTION: usize = 5;
const MAX_REASONING_EFFORT_CHARS_IN_SPAWN_AGENT_DESCRIPTION: usize = 64;

#[derive(Debug, Clone)]
pub struct SpawnAgentToolOptions {
    pub available_models: Vec<ModelPreset>,
    pub agent_type_description: String,
    pub expose_agent_type: bool,
    pub hide_agent_type_model_reasoning: bool,
    pub expose_spawn_agent_model_overrides: bool,
    pub expose_service_tier: bool,
    pub expose_environment_ids: bool,
    pub model_catalog_in_context: bool,
    pub hide_model_catalog_in_context: bool,
    pub usage_hint_text: Option<String>,
    pub message_delivery: MultiAgentMessageDelivery,
}

impl Default for SpawnAgentToolOptions {
    fn default() -> Self {
        Self {
            available_models: Vec::new(),
            agent_type_description: String::new(),
            expose_agent_type: true,
            hide_agent_type_model_reasoning: false,
            expose_spawn_agent_model_overrides: false,
            expose_service_tier: false,
            expose_environment_ids: false,
            model_catalog_in_context: false,
            hide_model_catalog_in_context: false,
            usage_hint_text: None,
            message_delivery: MultiAgentMessageDelivery::default(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WaitAgentTimeoutOptions {
    pub default_timeout_ms: i64,
    pub min_timeout_ms: i64,
    pub max_timeout_ms: i64,
}

impl Default for WaitAgentTimeoutOptions {
    fn default() -> Self {
        Self {
            default_timeout_ms: super::multi_agents_common::DEFAULT_WAIT_TIMEOUT_MS,
            min_timeout_ms: super::multi_agents_common::MIN_WAIT_TIMEOUT_MS,
            max_timeout_ms: super::multi_agents_common::MAX_WAIT_TIMEOUT_MS,
        }
    }
}

pub fn create_spawn_agent_tool_v1(options: SpawnAgentToolOptions) -> ToolSpec {
    let available_models_description = (!options.model_catalog_in_context
        && !options.hide_agent_type_model_reasoning)
        .then(|| spawn_agent_models_description(&options.available_models));
    let model_precedence_guidance =
        (!options.hide_agent_type_model_reasoning).then_some(SPAWN_AGENT_MODEL_PRECEDENCE_GUIDANCE);
    let return_value_description =
        "Returns canonical agent id, nickname, assigned task path, and compact ref when available.";
    let mut properties = spawn_agent_common_properties_v1(&options.agent_type_description);
    properties.insert(
        "task".to_string(),
        JsonSchema::string(Some(
            "Optional task-path label. Relative labels resolve against your task path, or /root \
             if unset; absolute /root/... labels are root-scoped. Labels must be unique among \
             all owned members, including closed agents. Does not enable directory discovery."
                .to_string(),
        )),
    );
    if !options.expose_agent_type {
        properties.remove("agent_type");
    }
    if options.hide_agent_type_model_reasoning {
        hide_spawn_agent_metadata_options(&mut properties);
    } else if options.expose_service_tier {
        properties.insert("service_tier".to_string(), spawn_service_tier_schema());
    }

    ToolSpec::Namespace(ResponsesApiNamespace {
        name: MULTI_AGENT_V1_NAMESPACE.to_string(),
        description: MULTI_AGENT_V1_NAMESPACE_DESCRIPTION.to_string(),
        tools: vec![ResponsesApiNamespaceTool::Function(ResponsesApiTool {
            name: "spawn_agent".to_string(),
            description: spawn_agent_tool_description(
                available_models_description.as_deref(),
                options.model_catalog_in_context,
                (!options.hide_agent_type_model_reasoning
                    && !options.hide_model_catalog_in_context)
                    .then_some(SPAWN_AGENT_MODEL_CATALOG_GUIDANCE),
                model_precedence_guidance,
                return_value_description,
                options.usage_hint_text,
            ),
            strict: false,
            defer_loading: None,
            parameters: JsonSchema::object(properties, /*required*/ None, Some(false.into())),
            output_schema: Some(spawn_agent_output_schema_v1().into()),
        })],
    })
}

pub fn create_spawn_agent_tool_v2(
    options: SpawnAgentToolOptions,
    description_override: Option<&str>,
) -> ToolSpec {
    let available_models_description = (!options.model_catalog_in_context
        && options.expose_spawn_agent_model_overrides)
        .then(|| spawn_agent_models_description(&options.available_models));
    let model_precedence_guidance = options
        .expose_spawn_agent_model_overrides
        .then_some(SPAWN_AGENT_MODEL_PRECEDENCE_GUIDANCE);
    let mut properties =
        spawn_agent_common_properties_v2(&options.agent_type_description, options.message_delivery);
    if options.expose_environment_ids {
        properties.insert(
            "environment_ids".to_string(),
            JsonSchema::array(
                JsonSchema::string(/*description*/ None),
                Some("Limit the child and its descendants to these ready, inheritable environment IDs. Omit to inherit as usual. An empty list grants no execution environments.".to_string()),
            ),
        );
    }
    if !options.expose_agent_type {
        properties.remove("agent_type");
    }
    if !options.expose_spawn_agent_model_overrides {
        properties.remove("model");
        properties.remove("reasoning_effort");
    } else if options.expose_service_tier {
        properties.insert("service_tier".to_string(), spawn_service_tier_schema());
    }
    properties.insert(
        "task_name".to_string(),
        JsonSchema::string(Some(
            "Task name for the new agent. Use lowercase letters, digits, and underscores."
                .to_string(),
        )),
    );
    if options.message_delivery == MultiAgentMessageDelivery::EncryptedWithAudit {
        properties.insert(
            "task_message".to_string(),
            JsonSchema::string(Some(
                "Human-readable audit record of the delegated task. Keep it concise and complete."
                    .to_string(),
            )),
        );
    }
    let mut required = vec!["task_name".to_string()];
    if options.message_delivery == MultiAgentMessageDelivery::EncryptedWithAudit {
        required.push("task_message".to_string());
    }
    required.push("message".to_string());

    ToolSpec::Function(ResponsesApiTool {
        name: "spawn_agent".to_string(),
        description: spawn_agent_tool_description_v2(
            available_models_description.as_deref(),
            options.model_catalog_in_context,
            (options.expose_spawn_agent_model_overrides && !options.hide_model_catalog_in_context)
                .then_some(SPAWN_AGENT_MODEL_CATALOG_GUIDANCE),
            model_precedence_guidance,
            options.usage_hint_text,
            description_override,
        ),
        strict: false,
        defer_loading: None,
        parameters: JsonSchema::object(properties, Some(required), Some(false.into())),
        output_schema: Some(
            spawn_agent_output_schema_v2(options.hide_agent_type_model_reasoning).into(),
        ),
    })
}

pub fn create_send_input_tool_v1() -> ToolSpec {
    let mut targets = JsonSchema::array(
        JsonSchema::string(/*description*/ None),
        /*description*/ None,
    );
    targets.min_items = Some(1);
    let properties = BTreeMap::from([
        (
            "target".to_string(),
            JsonSchema::any_of(
                vec![JsonSchema::string(/*description*/ None), targets],
                Some("Agent selector or nonempty array of selectors. Arrays return one result per canonical receiver; aliases of the same receiver are sent once. Shared input and flags apply to every receiver. Errors and cancellation may follow acceptance; do not automatically retry the batch.".to_string()),
            ),
        ),
        (
            "message".to_string(),
            JsonSchema::string(Some(
                "Plain-text message. Use either message or items.".to_string(),
            )),
        ),
        ("items".to_string(), create_collab_input_items_schema()),
        (
            "interrupt".to_string(),
            JsonSchema::boolean(Some(
                "True interrupts the current task and handles this message immediately; false or omitted steers active work unless w contains q or z. Mailbox input (z) cannot interrupt."
                    .to_string(),
            )),
        ),
        (
            "w".to_string(),
            response_observation_schema(&format!(
                "{RESPONSE_OBSERVATION_DESCRIPTION} send_input only: z retains the payload in the receiver's mailbox for explicit check_mail consumption, without steering or starting a payload-bearing turn. Acceptance does not mean read or consumed. A later idle-boundary inventory may notify the receiver. If normalized f/x flags leave an effective f, zf also subscribes to the receiver's exact final turn after check_mail consumes this message or an idle inventory advertises it. The subscription does not expose mail contents or wake on unrelated busy turns. zf and fz are equivalent; plain z requests ordinary mailbox admission without a conditional final subscription, and zfx and zfxx remain ordinary mailbox admission after f/x cancellation. Repeated z and f flags follow their normal presence/count rules. z rejects c and q. If the receiver is not loaded, the successful result includes a hint to use resume_agent first; this does not load the receiver or consume the mail. Agents can send within their owned tree; cross-root mail is unsupported."
            )),
        ),
    ]);

    ToolSpec::Namespace(ResponsesApiNamespace {
        name: MULTI_AGENT_V1_NAMESPACE.to_string(),
        description: MULTI_AGENT_V1_NAMESPACE_DESCRIPTION.to_string(),
        tools: vec![ResponsesApiNamespaceTool::Function(ResponsesApiTool {
            name: "send_input".to_string(),
            description: "Send a message to any existing agent in the same owned tree, including parents and peers. Use interrupt=true only to redirect a descendant immediately. You should reuse the agent by send_input if you believe your assigned task is highly dependent on the context of a previous task."
                .to_string(),
            strict: false,
            defer_loading: None,
            parameters: JsonSchema::object(properties, Some(vec!["target".to_string()]), Some(false.into())),
            output_schema: Some(send_input_output_schema().into()),
        })],
    })
}

pub fn create_send_message_tool(message_delivery: MultiAgentMessageDelivery) -> ToolSpec {
    let mut properties = BTreeMap::from([
        (
            "target".to_string(),
            JsonSchema::string(Some(
                "Relative or canonical task name to message (from spawn_agent).".to_string(),
            )),
        ),
        (
            "message".to_string(),
            multi_agent_message_schema("Message to queue on the target agent.", message_delivery),
        ),
    ]);
    if message_delivery == MultiAgentMessageDelivery::EncryptedWithAudit {
        properties.insert(
            "task_message".to_string(),
            JsonSchema::string(Some(
                "Human-readable audit record of the message. Keep it concise and complete."
                    .to_string(),
            )),
        );
    }
    let mut required = vec!["target".to_string()];
    if message_delivery == MultiAgentMessageDelivery::EncryptedWithAudit {
        required.push("task_message".to_string());
    }
    required.push("message".to_string());

    ToolSpec::Function(ResponsesApiTool {
        name: "send_message".to_string(),
        description: "Send a message to an existing agent. The message will be delivered promptly. Does not trigger a new turn."
            .to_string(),
        strict: false,
        defer_loading: None,
        parameters: JsonSchema::object(properties, Some(required), Some(false.into())),
        output_schema: None,
    })
}

pub fn create_followup_task_tool(message_delivery: MultiAgentMessageDelivery) -> ToolSpec {
    let mut properties = BTreeMap::from([
        (
            "target".to_string(),
            JsonSchema::string(Some(
                "Agent id or canonical task name to send a follow-up task to (from spawn_agent)."
                    .to_string(),
            )),
        ),
        (
            "message".to_string(),
            multi_agent_message_schema(
                "Follow-up task to send to the target agent.",
                message_delivery,
            ),
        ),
    ]);
    if message_delivery == MultiAgentMessageDelivery::EncryptedWithAudit {
        properties.insert(
            "task_message".to_string(),
            JsonSchema::string(Some(
                "Human-readable audit record of the follow-up task. Keep it concise and complete."
                    .to_string(),
            )),
        );
    }
    let mut required = vec!["target".to_string()];
    if message_delivery == MultiAgentMessageDelivery::EncryptedWithAudit {
        required.push("task_message".to_string());
    }
    required.push("message".to_string());

    ToolSpec::Function(ResponsesApiTool {
        name: "followup_task".to_string(),
        description: "Send a follow-up task to an existing non-root target agent and trigger a turn if it is idle. If the target is already running, deliver the task promptly at message boundaries while sampling, or after the pending tool call completes."
            .to_string(),
        strict: false,
        defer_loading: None,
        parameters: JsonSchema::object(properties, Some(required), Some(false.into())),
        output_schema: None,
    })
}

pub fn create_resume_agent_tool() -> ToolSpec {
    let mut properties = BTreeMap::from([
        (
            "id".to_string(),
            JsonSchema::string(Some("Agent to resume.".to_string())),
        ),
        (
            "task".to_string(),
            JsonSchema::string(Some(
                "Optional assignment path for cross-root adoption of a closed agent. Relative paths resolve from the caller. Cannot relabel an agent already owned by this root."
                    .to_string(),
            )),
        ),
        (
            "w".to_string(),
            response_observation_schema(RESPONSE_OBSERVATION_REFERENCE_DESCRIPTION),
        ),
    ]);
    properties.extend(super::multi_agents_resume_spec::resume_model_properties());

    ToolSpec::Namespace(ResponsesApiNamespace {
        name: MULTI_AGENT_V1_NAMESPACE.to_string(),
        description: MULTI_AGENT_V1_NAMESPACE_DESCRIPTION.to_string(),
        tools: vec![ResponsesApiNamespaceTool::Function(ResponsesApiTool {
            name: "resume_agent".to_string(),
            description:
                "Resume a previously closed agent so it can receive send_input and wait_agent calls. Optional model and reasoning_effort also update an already loaded agent's future turns without interrupting its current work. Omitted fields preserve that agent's saved settings. Use explicit overrides only when requested by the user or applicable AGENTS.md/skill instructions. Cannot target current thread."
                    .to_string(),
            strict: false,
            defer_loading: None,
            parameters: JsonSchema::object(properties, Some(vec!["id".to_string()]), Some(false.into())),
            output_schema: Some(resume_agent_output_schema().into()),
        })],
    })
}

pub fn create_wait_agent_tool_v1(options: WaitAgentTimeoutOptions) -> ToolSpec {
    ToolSpec::Namespace(ResponsesApiNamespace {
        name: MULTI_AGENT_V1_NAMESPACE.to_string(),
        description: MULTI_AGENT_V1_NAMESPACE_DESCRIPTION.to_string(),
        tools: vec![ResponsesApiNamespaceTool::Function(ResponsesApiTool {
            name: "wait_agent".to_string(),
            description: "Wait when a result is required before next action or a timeout is useful. Returns when any target reaches final status or timeout expires; completed status includes final message. Pending or new user/agent input to the active turn also ends the wait early with return_reason input, leaving that input queued for continuation, even from senders outside targets. Direct calls also return for pending mail from selected senders and request its structured delivery after the accepted tool result, on every return reason; this does not guarantee a delivered count. Mail selection grants no status authority: foreign UUID targets appear only in mail_only_targets, never as fabricated final statuses. Completion wins when both completion and mail are ready. Nested/code-mode calls retain controlled-target completion/timeout behavior and active-input interruption, and do not claim or drain mail. For same target turn, wait_agent and w containing f are alternatives, not a sequence; an f subscription remains active through commentary and other work until completion. A q reply arrives in your next turn; wait_agent can return for the preceding target turn before queue admission."
                .to_string(),
            strict: false,
            defer_loading: None,
            parameters: wait_agent_tool_parameters_v1(options),
            output_schema: Some(wait_output_schema_v1().into()),
        })],
    })
}

pub fn create_wait_agent_tool_v2(options: WaitAgentTimeoutOptions) -> ToolSpec {
    ToolSpec::Function(ResponsesApiTool {
        name: "wait_agent".to_string(),
        description: "Wait for a mailbox update from any live agent, including queued messages and final-status notifications. The wait also ends early when new user input is steered into the active turn. Does not return the content; returns either a summary of which agents have updates (if any), an interruption summary for steered input, or a timeout summary if no activity arrives before the deadline."
            .to_string(),
        strict: false,
        defer_loading: None,
        parameters: wait_agent_tool_parameters_v2(options),
        output_schema: Some(wait_output_schema_v2().into()),
    })
}

pub fn create_list_agents_tool() -> ToolSpec {
    let properties = BTreeMap::from([(
        "path_prefix".to_string(),
        JsonSchema::string(Some(
            "Task-path prefix filter without a trailing slash. Omit to list all live agents."
                .to_string(),
        )),
    )]);

    ToolSpec::Function(ResponsesApiTool {
        name: "list_agents".to_string(),
        description:
            "List live agents in the current root thread tree. Optionally filter by task-path prefix."
                .to_string(),
        strict: false,
        defer_loading: None,
        parameters: JsonSchema::object(properties, /*required*/ None, Some(false.into())),
        output_schema: Some(list_agents_output_schema().into()),
    })
}

pub fn create_close_agent_tool_v1() -> ToolSpec {
    let properties = BTreeMap::from([
        (
            "target".to_string(),
            JsonSchema::string(Some("Agent to close.".to_string())),
        ),
        (
            "detach".to_string(),
            JsonSchema::boolean(Some(
                "Promote this owned idle child branch to an independent root while preserving UUIDs and history. Omit or false for ordinary close. Cannot combine with w; busy branches refuse without interrupting work.".into(),
            )),
        ),
        (
            "w".to_string(),
            response_observation_schema(
                "Optional completed-response handling. Omit for passive replay when the exact response is absent from current model context. f: wake for replay. q: queue replay for your next turn. x: keep replay presentation-only. c and m have no effect because close starts no target turn. Flags accept any order and repetitions. f and x cancel pairwise: equal counts mean passive replay, more f means wake, and more x means presentation-only. Repeated q has the same effect as one q.",
            ),
        ),
    ]);

    ToolSpec::Namespace(ResponsesApiNamespace {
        name: MULTI_AGENT_V1_NAMESPACE.to_string(),
        description: MULTI_AGENT_V1_NAMESPACE_DESCRIPTION.to_string(),
        tools: vec![ResponsesApiNamespaceTool::Function(ResponsesApiTool {
            name: "close_agent".to_string(),
            description: "Close an agent and any open descendants when they are no longer needed, and return the target agent's previous status before shutdown was requested. A completed response is replayed only when it is absent from current model context; use w to change that replay handling. Completed agents remain open and count toward the concurrency limit until closed. Don't keep agents open for too long if they are not needed anymore. Cannot target current thread; return your result instead.".to_string(),
            strict: false,
            defer_loading: None,
            parameters: JsonSchema::object(properties, Some(vec!["target".to_string()]), Some(false.into())),
            output_schema: Some(close_agent_output_schema().into()),
        })],
    })
}

pub fn create_stop_agent_tool() -> ToolSpec {
    let properties = BTreeMap::from([(
        "target".to_string(),
        JsonSchema::string(Some(
            "Relative or canonical task name of the worker to stop.".to_string(),
        )),
    )]);

    ToolSpec::Function(ResponsesApiTool {
        name: "stop_agent".to_string(),
        description: "Stop a worker's current turn and release its slot. A message resumes the worker. If one is already queued, the worker can reclaim the slot immediately. Target your own path to finish after this batch unless new input is waiting or a send failed.".to_string(),
        strict: false,
        defer_loading: None,
        parameters: JsonSchema::object(properties, Some(vec!["target".to_string()]), Some(false.into())),
        output_schema: None,
    })
}

pub fn create_interrupt_agent_tool_v2() -> ToolSpec {
    let properties = BTreeMap::from([(
        "target".to_string(),
        JsonSchema::string(Some(
            "Agent id or canonical task name to interrupt (from spawn_agent).".to_string(),
        )),
    )]);

    ToolSpec::Function(ResponsesApiTool {
        name: "interrupt_agent".to_string(),
        description: "Interrupt an agent's current turn, if any, and return its previous status. The agent remains available for messages and follow-up tasks.".to_string(),
        strict: false,
        defer_loading: None,
        parameters: JsonSchema::object(properties, Some(vec!["target".to_string()]), Some(false.into())),
        output_schema: Some(
            agent_previous_status_output_schema(
                "The agent status observed before the interrupt request was handled.",
            )
            .into(),
        ),
    })
}

pub(super) fn agent_status_output_schema() -> Value {
    json!({
        "oneOf": [
            {
                "type": "string",
                "enum": ["pending_init", "running", "interrupted", "shutdown", "not_found"]
            },
            {
                "type": "object",
                "properties": {
                    "completed": {
                        "type": ["string", "null"]
                    }
                },
                "required": ["completed"],
                "additionalProperties": false
            },
            {
                "type": "object",
                "properties": {
                    "errored": {
                        "type": "string"
                    }
                },
                "required": ["errored"],
                "additionalProperties": false
            }
        ]
    })
}

fn spawn_agent_output_schema_v1() -> Value {
    json!({
        "type": "object",
        "properties": {
            "agent_id": {
                "type": "string",
                "description": "Thread identifier for the spawned agent."
            },
            "nickname": {
                "type": ["string", "null"],
                "description": "User-facing nickname for the spawned agent when available."
            },
            "ref": {
                "type": "string",
                "description": "Compact root-scoped ref preferred for V1 follow-up tools."
            },
            "task_path": {
                "type": ["string", "null"],
                "description": "Canonical assigned task path, or null when unassigned."
            }
        },
        "required": ["agent_id", "nickname", "task_path"],
        "additionalProperties": false
    })
}

fn spawn_agent_output_schema_v2(hide_agent_metadata: bool) -> Value {
    if hide_agent_metadata {
        return json!({
            "type": "object",
            "properties": {
                "task_name": {
                    "type": "string",
                    "description": "Canonical task name for the spawned agent."
                }
            },
            "required": ["task_name"],
            "additionalProperties": false
        });
    }

    json!({
        "type": "object",
        "properties": {
            "task_name": {
                "type": "string",
                "description": "Canonical task name for the spawned agent."
            },
            "nickname": {
                "type": ["string", "null"],
                "description": "User-facing nickname for the spawned agent when available."
            }
        },
        "required": ["task_name", "nickname"],
        "additionalProperties": false
    })
}

fn send_input_output_schema() -> Value {
    let single = json!({
        "type": "object",
        "properties": {
            "status": {
                "type": "string",
                "enum": ["submitted", "queued", "mailboxAccepted"],
                "description": "Input admission, not completion or model delivery: submitted directly, queued for its own turn, or accepted into the durable mailbox."
            },
            "hint": {
                "type": "string",
                "description": "Actionable mailbox guidance. Present when the receiver is not loaded and must be explicitly resumed before it can process the saved mail."
            }
        },
        "required": ["status"],
        "additionalProperties": false
    });
    json!({
        "anyOf": [
            single,
            {
                "type": "object",
                "properties": {
                    "results": {
                        "type": "array",
                        "items": {
                            "type": "object",
                            "properties": {
                                "target": {"type": "string"},
                                "status": {"type": "string", "enum": ["submitted", "queued", "mailboxAccepted", "error"]},
                                "error": {"type": "string"},
                                "hint": {"type": "string"}
                            },
                            "required": ["target", "status"],
                            "additionalProperties": false
                        }
                    }
                },
                "required": ["results"],
                "additionalProperties": false
            }
        ]
    })
}

fn list_agents_output_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "agents": {
                "type": "array",
                "items": {
                    "type": "object",
                    "properties": {
                        "agent_name": {
                            "type": "string",
                            "description": "Canonical task name for the agent when available, otherwise the agent id."
                        },
                        "agent_status": {
                            "type": "string",
                            "description": "Lifecycle summary only; roster discovery does not deliver the agent's final answer or error body.",
                            "enum": CompactAgentStatus::ALL
                        },
                        "last_task_message": {
                            "type": ["string", "null"],
                            "description": "Most recent user or inter-agent instruction received by the agent, when available."
                        }
                    },
                    "required": ["agent_name", "agent_status", "last_task_message"],
                    "additionalProperties": false
                },
                "description": "Live agents visible in the current root thread tree."
            }
        },
        "required": ["agents"],
        "additionalProperties": false
    })
}

fn resume_agent_output_schema() -> Value {
    let result = json!({
        "type": "object",
        "properties": {
            "nickname": {"type": ["string", "null"]},
            "task_path": {"type": ["string", "null"]},
            "status": {
                "type": "string",
                "enum": ["idle", "running", "interrupted", "errored", "closed", "notFound"]
            },
            "error": {"type": "string"},
            "adoption": {
                "type": "object",
                "description": "Committed assignment labels after cross-root adoption; omitted for ordinary resume.",
                "properties": {
                    "task_path": {"type": ["string", "null"]},
                    "task_path_mapping": {
                        "type": "array",
                        "items": {
                            "type": "object",
                            "properties": {
                                "threadId": {"type": "string"},
                                "previousTaskPath": {"type": ["string", "null"]},
                                "taskPath": {"type": ["string", "null"]}
                            },
                            "required": ["threadId", "previousTaskPath", "taskPath"],
                            "additionalProperties": false
                        }
                    }
                },
                "required": ["task_path", "task_path_mapping"],
                "additionalProperties": false
            }
        },
        "required": ["nickname", "task_path", "status"],
        "additionalProperties": false,
        "if": {"properties": {"status": {"const": "errored"}}},
        "then": {"required": ["error"]},
        "else": {"not": {"required": ["error"]}}
    });
    // Full object variants also keep code-mode's TypeScript renderer from dropping the common
    // fields when it renders oneOf. Exactly one identity is present in the model projection.
    let mut with_ref = result.clone();
    with_ref["properties"]["ref"] = json!({
        "type": "string",
        "description": "Compact root-scoped ref preferred for V1 follow-up tools."
    });
    with_ref["required"] = json!(["ref", "nickname", "task_path", "status"]);
    let mut with_id = result;
    with_id["properties"]["agent_id"] = json!({
        "type": "string",
        "description": "Canonical UUID fallback when no root-scoped ref is available."
    });
    with_id["required"] = json!(["agent_id", "nickname", "task_path", "status"]);
    json!({
        "oneOf": [with_ref, with_id]
    })
}

fn wait_output_schema_v1() -> Value {
    json!({
        "type": "object",
        "properties": {
            "status": {
                "type": "object",
                "description": "Final statuses keyed by the original controlled target selector. Omitted when no final status is returned.",
                "additionalProperties": agent_status_output_schema()
            },
            "timed_out": {
                "type": "boolean",
                "description": "Whether the wait call returned due to timeout rather than completion, selected mail, active input, or fixed-claim recovery."
            },
            "return_reason": {
                "type": "string",
                "enum": ["mail", "completion", "input", "timeout", "recovery"],
                "description": "Input means user/agent input is queued for the originating active turn; it is not consumed by the wait. Recovery resumes this invocation's existing fixed mailbox claim without waiting for new mail; an already recorded canonical result is reused."
            },
            "mail_only_targets": {
                "type": "array",
                "items": {"type": "string"},
                "description": "Canonical UUIDs selected for mail without status authority; omitted when empty. No status is observed for these targets."
            }
        },
        "required": ["timed_out", "return_reason"],
        "additionalProperties": false
    })
}

fn wait_output_schema_v2() -> Value {
    json!({
        "type": "object",
        "properties": {
            "message": {
                "type": "string",
                "description": "Brief wait summary without the agent's final content, including any timeout adjustment."
            },
            "timed_out": {
                "type": "boolean",
                "description": "Whether the wait call returned because no mailbox update arrived before the timeout."
            }
        },
        "required": ["message", "timed_out"],
        "additionalProperties": false
    })
}

fn agent_previous_status_output_schema(previous_status_description: &str) -> Value {
    json!({
        "type": "object",
        "properties": {
            "previous_status": {
                "description": previous_status_description,
                "allOf": [agent_status_output_schema()]
            }
        },
        "required": ["previous_status"],
        "additionalProperties": false
    })
}

fn close_agent_output_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "previous_status": {
                "description": "The agent status observed before shutdown was requested. A completed payload is omitted when delivered separately, already visible, queued, or presentation-only.",
                "allOf": [agent_status_output_schema()]
            },
            "response_delivery": {
                "type": "string",
                "description": "How the completed response was handled."
            },
            "detached": {
                "type": "object",
                "description": "Present only after successful independent-root promotion. Resume its thread_id in a new TUI, or explicitly resume by UUID from Main to reattach.",
                "properties": {
                    "thread_id": {"type": "string"},
                    "previous_root_thread_id": {"type": "string"},
                    "unloaded_thread_ids": {"type": "array", "items": {"type": "string"}}
                },
                "required": ["thread_id", "previous_root_thread_id", "unloaded_thread_ids"],
                "additionalProperties": false
            }
        },
        "required": ["previous_status", "response_delivery"],
        "additionalProperties": false
    })
}

fn create_collab_input_items_schema() -> JsonSchema {
    let properties = BTreeMap::from([
        (
            "type".to_string(),
            JsonSchema::string(Some(
                "Input item type: text, image, local_image, audio, local_audio, skill, or mention."
                    .to_string(),
            )),
        ),
        (
            "text".to_string(),
            JsonSchema::string(Some("Text content when type is text.".to_string())),
        ),
        (
            "image_url".to_string(),
            JsonSchema::string(Some("Image URL when type is image.".to_string())),
        ),
        (
            "audio_url".to_string(),
            JsonSchema::string(Some("Audio data URL when type is audio.".to_string())),
        ),
        (
            "path".to_string(),
            JsonSchema::string(Some(
                "Path when type is local_image/local_audio/skill, or structured mention target such as app://<connector-id> or plugin://<plugin-name>@<marketplace-name> when type is mention."
                    .to_string(),
            )),
        ),
        (
            "name".to_string(),
            JsonSchema::string(Some("Display name when type is skill or mention.".to_string())),
        ),
    ]);

    JsonSchema::array(JsonSchema::object(properties, /*required*/ None, Some(false.into())), Some(
            "Structured input items. Use this to pass explicit mentions (for example app:// connector paths)."
                .to_string(),
        ))
}

fn spawn_service_tier_schema() -> JsonSchema {
    JsonSchema::string(Some(
        SPAWN_AGENT_SERVICE_TIER_OVERRIDE_DESCRIPTION.to_string(),
    ))
}

fn spawn_agent_common_properties_v1(agent_type_description: &str) -> BTreeMap<String, JsonSchema> {
    BTreeMap::from([
        (
            "message".to_string(),
            JsonSchema::string(Some(
                "Initial plain-text task for the new agent. Use either message or items."
                    .to_string(),
            )),
        ),
        ("items".to_string(), create_collab_input_items_schema()),
        (
            "agent_type".to_string(),
            JsonSchema::string(Some(format!(
                "{SPAWN_AGENT_TYPE_OVERRIDE_DESCRIPTION_V1}\n{agent_type_description}"
            ))),
        ),
        (
            "fork_context".to_string(),
            JsonSchema::boolean(Some(
                "False or omitted starts with only the initial prompt and is preferred. True inherits parent history and requires explicit user configuration."
                    .to_string(),
            )),
        ),
        (
            "model".to_string(),
            JsonSchema::string(Some(
                SPAWN_AGENT_MODEL_OVERRIDE_DESCRIPTION.to_string(),
            )),
        ),
        (
            "reasoning_effort".to_string(),
            JsonSchema::string(Some(
                SPAWN_AGENT_REASONING_OVERRIDE_DESCRIPTION.to_string(),
            )),
        ),
        (
            "w".to_string(),
            response_observation_schema(RESPONSE_OBSERVATION_REFERENCE_DESCRIPTION),
        ),
    ])
}

fn response_observation_schema(description: &str) -> JsonSchema {
    JsonSchema::string(Some(description.to_string()))
}

fn spawn_agent_common_properties_v2(
    agent_type_description: &str,
    message_delivery: MultiAgentMessageDelivery,
) -> BTreeMap<String, JsonSchema> {
    BTreeMap::from([
        (
            "message".to_string(),
            multi_agent_message_schema("Initial task for the new agent.", message_delivery),
        ),
        (
            "agent_type".to_string(),
            JsonSchema::string(Some(format!(
                "Agent type override for the new agent. Omit unless explicitly asked. The selected role applies regardless of how much parent history is inherited.\n{agent_type_description}"
            ))),
        ),
        (
            "fork_turns".to_string(),
            JsonSchema::string(Some(
                "Optional parent turns to inherit. Omit or use `none` by default. `all` or a positive integer string such as `3` requires explicit user configuration; omission uses `features.multi_agent_v2.default_fork_turns`, which defaults to `none`."
                    .to_string(),
            )),
        ),
        (
            "model".to_string(),
            JsonSchema::string(Some(
                SPAWN_AGENT_MODEL_OVERRIDE_DESCRIPTION.to_string(),
            )),
        ),
        (
            "reasoning_effort".to_string(),
            JsonSchema::string(Some(
                SPAWN_AGENT_REASONING_OVERRIDE_DESCRIPTION.to_string(),
            )),
        ),
    ])
}

fn multi_agent_message_schema(
    description: &str,
    message_delivery: MultiAgentMessageDelivery,
) -> JsonSchema {
    let delivery_description = match message_delivery {
        MultiAgentMessageDelivery::Encrypted => " Responses encrypts this field.",
        MultiAgentMessageDelivery::EncryptedWithAudit => {
            " Responses encrypts this field for opaque delivery; provide the separate human-readable audit field copy too."
        }
        MultiAgentMessageDelivery::Plaintext => " Plaintext.",
    };
    let schema = JsonSchema::string(Some(format!(
        "{description}{delivery_description} The combined message payload for this call must not exceed {MAX_AGENT_MESSAGE_PAYLOAD_BYTES} bytes."
    )));
    match message_delivery {
        MultiAgentMessageDelivery::Encrypted | MultiAgentMessageDelivery::EncryptedWithAudit => {
            schema.with_encrypted()
        }
        MultiAgentMessageDelivery::Plaintext => schema,
    }
}

fn hide_spawn_agent_metadata_options(properties: &mut BTreeMap<String, JsonSchema>) {
    properties.remove("agent_type");
    properties.remove("model");
    properties.remove("reasoning_effort");
    properties.remove("service_tier");
}

fn spawn_agent_tool_description(
    available_models_description: Option<&str>,
    model_catalog_in_context: bool,
    model_catalog_guidance: Option<&str>,
    model_precedence_guidance: Option<&str>,
    return_value_description: &str,
    usage_hint_text: Option<String>,
) -> String {
    let model_catalog_guidance = model_catalog_guidance.unwrap_or_default();
    let model_precedence_guidance = model_precedence_guidance.unwrap_or_default();

    let tool_description = if model_catalog_in_context {
        format!(
            r#"
        Spawn a sub-agent for a well-scoped task. {return_value_description} {model_precedence_guidance}
{model_catalog_guidance}"#
        )
    } else {
        let available_models_description = available_models_description.unwrap_or_default();
        format!(
            r#"
        {available_models_description}
        Spawn a sub-agent for a well-scoped task. {return_value_description} {model_precedence_guidance}"#
        )
    };

    if let Some(usage_hint_text) = usage_hint_text {
        return format!(
            r#"
        {tool_description}
{usage_hint_text}"#
        );
    }
    let agent_role_usage_hint = if model_catalog_in_context {
        ""
    } else if available_models_description.is_some() {
        "\nAgent-role guidance below only helps choose which agent to use after spawning is already authorized; it never authorizes spawning by itself."
    } else {
        "\n"
    };
    format!(
        r#"
        {tool_description}
{SPAWN_AGENT_MODEL_OVERRIDE_GUIDANCE} Follow the guidance below.

Do not spawn sub-agents unless the user or applicable AGENTS.md/skill instructions explicitly ask for sub-agents, delegation, or parallel agent work.
Requests for depth, thoroughness, research, investigation, or detailed codebase analysis do not count as permission to spawn.{agent_role_usage_hint}

### When to delegate vs. do the subtask yourself
- Plan first: keep the immediate critical-path task local, and delegate only useful, bounded side work that can proceed in parallel.
- Keep tightly coupled or urgent work local; use an agent when its task is concrete and self-contained.

### Designing delegated subtasks
- Delegate concrete, non-overlapping work that materially advances the task; do not duplicate unresolved work or issue redundant delegations.
- Keep each delegation narrow and self-contained, with a clear output and disjoint write scope.

### After you delegate
- Continue useful independent work while agents run; wait only when the result is needed for the next critical-path step, then review it before integrating.

### Parallel delegation patterns
- Use parallel delegation for independent, non-overlapping tasks when it materially advances the work."#
    )
}

fn spawn_agent_tool_description_v2(
    available_models_description: Option<&str>,
    model_catalog_in_context: bool,
    model_catalog_guidance: Option<&str>,
    model_precedence_guidance: Option<&str>,
    usage_hint_text: Option<String>,
    description: Option<&str>,
) -> String {
    let model_catalog_guidance = model_catalog_guidance.unwrap_or_default();
    let model_precedence_guidance = model_precedence_guidance.unwrap_or_default();

    let (catalog_prefix, catalog_suffix) = if model_catalog_in_context {
        let mut guidance = format!("\n{model_catalog_guidance}");
        if !model_precedence_guidance.is_empty() {
            guidance.push('\n');
            guidance.push_str(SPAWN_AGENT_MODEL_OVERRIDE_GUIDANCE);
        }
        (String::new(), guidance)
    } else {
        let available_models_description = available_models_description.unwrap_or_default();
        (
            format!("        {available_models_description}\n"),
            String::new(),
        )
    };
    let tool_description = if let Some(description) = description {
        format!(
            r#"
{catalog_prefix}        {description}
{model_precedence_guidance}{catalog_suffix}"#
        )
    } else {
        format!(
            r#"
{catalog_prefix}        Spawns an agent to work on the specified task. If your current task is `/root/task1` and you spawn_agent with task_name "task_3" the agent will have canonical task name `/root/task1/task_3`.
You are then able to refer to this agent as `task_3` or `/root/task1/task_3` interchangeably. However an agent `/root/task2/task_3` would only be able to communicate with this agent via its canonical name `/root/task1/task_3`.
The spawned agent will have the same tools as you and the ability to spawn its own subagents.
{model_precedence_guidance}{catalog_suffix}
It will be able to send you and other running agents messages, and its final answer will be provided to you when it finishes.
The new agent's canonical task name will be provided to it along with the message.

Use no inherited context by default. Request parent turns only when the task cannot be specified in the initial message and user configuration allows history forks."#
        )
    };

    if let Some(usage_hint_text) = usage_hint_text {
        return format!(
            r#"
        {tool_description}
{usage_hint_text}"#
        );
    }
    tool_description
}

fn spawn_agent_models_description(models: &[ModelPreset]) -> String {
    render_spawn_agent_models(models, MAX_MODEL_OVERRIDES_IN_SPAWN_AGENT_DESCRIPTION)
}

pub(crate) fn render_spawn_agent_models(models: &[ModelPreset], limit: usize) -> String {
    let visible_models: Vec<&ModelPreset> = models
        .iter()
        .filter(|model| model.show_in_picker)
        .take(limit)
        .collect();
    if visible_models.is_empty() {
        return "No picker-visible model overrides are currently loaded.".to_string();
    }

    let model_descriptions = visible_models
        .into_iter()
        .map(|model| {
            let default_reasoning_effort = &model.default_reasoning_effort;
            let efforts = model
                .supported_reasoning_efforts
                .iter()
                .map(|preset| {
                    let effort = preset.effort.as_str();
                    let effort = match effort
                        .char_indices()
                        .nth(MAX_REASONING_EFFORT_CHARS_IN_SPAWN_AGENT_DESCRIPTION)
                    {
                        Some((index, _)) => &effort[..index],
                        None => effort,
                    };
                    if &preset.effort == default_reasoning_effort {
                        format!("{effort} (default)")
                    } else {
                        effort.to_string()
                    }
                })
                .collect::<Vec<_>>()
                .join(", ");
            let reasoning_efforts_suffix = if efforts.is_empty() {
                String::new()
            } else {
                format!(" Reasoning efforts: {efforts}.")
            };
            let service_tiers = model
                .service_tiers
                .iter()
                .map(|tier| tier.id.as_str())
                .collect::<Vec<_>>()
                .join(", ");
            let service_tiers_suffix = if service_tiers.is_empty() {
                String::new()
            } else {
                format!(" Service tiers: {service_tiers}.")
            };
            let model_slug = &model.model;
            let description = &model.description;
            format!(
                "- `{model_slug}`: {description}{reasoning_efforts_suffix}{service_tiers_suffix}"
            )
        })
        .collect::<Vec<_>>()
        .join("\n");
    format!("Available explicit model overrides:\n{model_descriptions}")
}

fn wait_agent_tool_parameters_v1(options: WaitAgentTimeoutOptions) -> JsonSchema {
    let properties = BTreeMap::from([
        (
            "targets".to_string(),
            JsonSchema::array(
                JsonSchema::string(/*description*/ None),
                Some(
                    "Agents to wait on. Pass multiple to wait for whichever finishes first. Direct calls also select the union of these senders' mail and accept canonical UUIDs without granting status authority. User mail is not selected."
                        .to_string(),
                ),
            ),
        ),
        (
            "timeout_ms".to_string(),
            JsonSchema::number(Some(format!(
                "Timeout in milliseconds. Defaults to {}, min {}, max {}. Prefer longer waits (minutes) to avoid busy polling.",
                options.default_timeout_ms, options.min_timeout_ms, options.max_timeout_ms,
            ))),
        ),
    ]);

    JsonSchema::object(
        properties,
        Some(vec!["targets".to_string()]),
        Some(false.into()),
    )
}

fn wait_agent_tool_parameters_v2(options: WaitAgentTimeoutOptions) -> JsonSchema {
    let properties = BTreeMap::from([(
        "timeout_ms".to_string(),
        JsonSchema::number(Some(format!(
            "Timeout in milliseconds. Defaults to {}, min {}, max {}.",
            options.default_timeout_ms, options.min_timeout_ms, options.max_timeout_ms,
        ))),
    )]);

    JsonSchema::object(properties, /*required*/ None, Some(false.into()))
}

#[cfg(test)]
#[path = "multi_agents_spec_tests.rs"]
mod tests;
