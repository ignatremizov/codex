//! User-invoked MCP context and the stable, non-Apps prompt contract.
//!
//! Capturing a step only proposes exposure. The first sampling request freezes
//! the declarations it actually advertises; prewarm, status and idle activation
//! cannot freeze them. These snapshots are prompt data, never call authorization.

use super::TurnInput;
use super::session::Session;
use super::step_context::StepContext;
use crate::config::Config;
use crate::context::ContextualUserFragment;
use crate::context::McpServerUseInstructions;
use crate::mcp_tool_exposure::McpToolExposure;
use crate::mcp_tool_exposure::build_mcp_tool_exposure;
use crate::mcp_tool_exposure::filter_codex_apps_mcp_tools;
use crate::state::ActiveTurn;
use codex_config::McpServerAuth;
use codex_history::ResponseItemEnvelope;
#[cfg(test)]
use codex_history::RolloutItem;
use codex_mcp::CODEX_APPS_MCP_SERVER_NAME;
use codex_mcp::EffectiveMcpServer;
use codex_mcp::McpBinding;
use codex_mcp::McpServerKey;
use codex_mcp::McpServerSource;
use codex_mcp::ResolvedMcpCatalog;
use codex_mcp::ToolInfo;
use codex_mcp::tool_is_model_visible;
use codex_protocol::models::ContentItem;
use codex_protocol::models::ResponseItem;
use codex_protocol::openai_models::ModelInfo;
use codex_tools::ResponsesApiNamespaceTool;
use codex_tools::ToolSpec;
use std::collections::HashMap;
use std::collections::HashSet;
use std::sync::Arc;
use std::sync::Mutex;
use tokio::sync::Mutex as AsyncMutex;

pub(crate) struct McpPromptState {
    pub(crate) startup_servers: HashMap<McpServerKey, EffectiveMcpServer>,
    direct_tools: Mutex<Option<HashMap<String, FrozenMcpTool>>>,
    pub(super) first_turn_servers: AsyncMutex<Vec<String>>,
}

#[derive(Clone, Debug, PartialEq)]
struct FrozenMcpTool {
    tool: ToolInfo,
    requires_live_catalog: bool,
}

impl McpPromptState {
    pub(super) fn new(startup_servers: HashMap<McpServerKey, EffectiveMcpServer>) -> Self {
        Self {
            startup_servers,
            direct_tools: Mutex::new(None),
            first_turn_servers: AsyncMutex::new(Vec::new()),
        }
    }

    pub(crate) fn exposure(
        &self,
        binding: &McpBinding,
        config: &Config,
        apps_enabled: bool,
        selected_connectors: &HashSet<String>,
        search_enabled: bool,
    ) -> McpToolExposure {
        let tools = binding
            .tools()
            .iter()
            .map(|tool| (tool.canonical_tool_name().to_string(), tool.clone()))
            .collect::<HashMap<_, _>>();
        let startup_tools = tools
            .iter()
            .filter(|(_, tool)| {
                self.startup_servers
                    .get(tool.server_key())
                    .is_some_and(|server| {
                        server.enabled() && server.config().allow_implicit_invocation
                    })
            })
            .map(|(name, tool)| (name.clone(), tool.clone()))
            .collect();
        let connectors = apps_enabled
            .then(|| crate::connectors::accessible_connectors_from_mcp_tools(binding.tools()));
        let selected = connectors
            .iter()
            .flatten()
            .filter(|connector| selected_connectors.contains(&connector.id))
            .cloned()
            .collect::<Vec<_>>();
        let mut exposure = build_mcp_tool_exposure(
            &tools,
            &startup_tools,
            connectors.as_deref(),
            &selected,
            (config, &binding.config().mcp_server_catalog),
            &self.startup_servers,
            search_enabled,
        );
        if let Some(frozen) = self
            .direct_tools
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
        {
            for (name, tool) in std::mem::take(&mut exposure.direct_tools) {
                if tool.server_name() == CODEX_APPS_MCP_SERVER_NAME {
                    exposure.direct_tools.insert(name, tool);
                } else if !frozen.contains_key(&name) {
                    // A planned direct tool may only have been exposed through Code Mode.
                    // Freezing its absent declaration must not remove that callable runtime.
                    exposure
                        .deferred_tools
                        .get_or_insert_with(HashMap::new)
                        .insert(name, tool);
                }
            }
            // Ordinary declarations stay frozen independently of live call authorization.
            // Plugin and enterprise-authenticated declarations follow their live catalog.
            exposure
                .direct_tools
                .extend(frozen.iter().filter_map(|(name, frozen)| {
                    let tool = &frozen.tool;
                    let listed = tools.get(name);
                    if listed.is_some_and(|current| current.server_key() != tool.server_key()) {
                        return None;
                    }
                    let current = binding.tool_info(tool.server_key(), tool.tool.name.as_ref());
                    if current.is_some_and(|tool| !tool_is_model_visible(tool)) {
                        return None;
                    }
                    // A refreshed catalog can advertise a tool before its client is ready.
                    // Dispatch still resolves and authorizes the exact binding when called.
                    (!frozen.requires_live_catalog || listed.is_some())
                        .then(|| (name.clone(), tool.clone()))
                }));
            exposure.allow_direct_fallback = false;
        }
        if let Some(deferred) = exposure.deferred_tools.as_mut() {
            deferred.retain(|name, _| !exposure.direct_tools.contains_key(name));
        }
        exposure
    }

    pub(super) fn freeze(
        &self,
        tools: &[ToolInfo],
        specs: &[ToolSpec],
        catalog: &ResolvedMcpCatalog,
    ) {
        let mut frozen = self
            .direct_tools
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if frozen.is_some() {
            return;
        }
        let direct = direct_inventory(tools, specs)
            .into_iter()
            .map(|(name, tool)| {
                let key = tool.server_key();
                let live_registration = catalog.server(key).is_some_and(|server| {
                    matches!(
                        server.source(),
                        McpServerSource::Plugin(_) | McpServerSource::SelectedPlugin(_)
                    ) || matches!(server.config().auth, McpServerAuth::EmaAuth)
                });
                let startup_ema_auth = self
                    .startup_servers
                    .get(key)
                    .is_some_and(|server| matches!(server.config().auth, McpServerAuth::EmaAuth));
                let requires_live_catalog = live_registration || startup_ema_auth;
                (
                    name,
                    FrozenMcpTool {
                        tool,
                        requires_live_catalog,
                    },
                )
            });
        *frozen = Some(direct.collect());
    }
}

fn direct_inventory(tools: &[ToolInfo], specs: &[ToolSpec]) -> HashMap<String, ToolInfo> {
    tools
        .iter()
        .filter(|tool| {
            tool.server_name() != CODEX_APPS_MCP_SERVER_NAME
                && specs.iter().any(|spec| {
                    let name = tool.canonical_tool_name().with_default_namespace();
                    match spec {
                        ToolSpec::Function(function) => {
                            name.namespace.as_deref()
                                == Some(codex_protocol::DEFAULT_FUNCTION_NAMESPACE)
                                && function.name == name.name
                        }
                        ToolSpec::Namespace(namespace) => {
                            name.namespace.as_deref() == Some(namespace.name.as_str())
                                && namespace.tools.iter().any(|tool| match tool {
                                    ResponsesApiNamespaceTool::Function(function) => {
                                        function.name == name.name
                                    }
                                    ResponsesApiNamespaceTool::Custom(_) => false,
                                })
                        }
                        ToolSpec::Freeform(_)
                        | ToolSpec::ToolSearch { .. }
                        | ToolSpec::WebSearch { .. } => false,
                    }
                })
        })
        .map(|tool| (tool.canonical_tool_name().to_string(), tool.clone()))
        .collect()
}

pub(crate) fn is_mcp_use_input(input: &TurnInput) -> bool {
    matches!(input, TurnInput::ResponseItem(envelope)
        if McpServerUseInstructions::matches_response_item(&envelope.item))
}

fn use_text(item: &ResponseItem, server_name: &str) -> Option<String> {
    let ResponseItem::Message { role, content, .. } = item else {
        return None;
    };
    if role != "developer" {
        return None;
    }
    content.iter().find_map(|content| match content {
        ContentItem::InputText { text }
            if McpServerUseInstructions::parse_server_name(text).as_deref()
                == Some(server_name) =>
        {
            Some(text.clone())
        }
        ContentItem::InputText { .. }
        | ContentItem::OutputText { .. }
        | ContentItem::InputImage { .. }
        | ContentItem::InputAudio { .. } => None,
    })
}

fn render_inventory(
    server_key: &McpServerKey,
    config: &Config,
    binding: Option<&McpBinding>,
) -> ResponseItemEnvelope {
    let tools: &[ToolInfo] = binding.map_or(&[], McpBinding::tools);
    let tools: Box<dyn Iterator<Item = &ToolInfo>> = if let Some(binding) = binding
        && server_key.name() == CODEX_APPS_MCP_SERVER_NAME
    {
        Box::new(filter_codex_apps_mcp_tools(
            tools,
            config,
            &binding.config().mcp_server_catalog,
        ))
    } else {
        Box::new(tools.iter())
    };
    let mut tools = tools
        .filter(|tool| tool.server_key() == server_key && tool_is_model_visible(tool))
        .map(|tool| (tool.canonical_tool_name().to_string(), tool))
        .collect::<Vec<_>>();
    tools.sort_by(|(left, _), (right, _)| left.cmp(right));
    let inventory = tools
        .into_iter()
        .map(|(name, tool)| serde_json::json!({"canonical_tool_name": name, "tool_info": tool}))
        .collect::<Vec<_>>();
    let fragment = McpServerUseInstructions::new(
        server_key.name().to_owned(),
        serde_json::to_string_pretty(&inventory).unwrap_or_else(|_| "[]".to_string()),
    );
    ResponseItemEnvelope::new(ContextualUserFragment::into(fragment))
}

impl Session {
    pub(crate) async fn latest_mcp_server_use_context_text(
        &self,
        server_name: &str,
    ) -> Option<String> {
        let queued = self.input_queue.queued_turn_inputs().await;
        let mut pending = queued;
        let active_state = self
            .active_turn
            .lock()
            .await
            .as_ref()
            .map(|active| Arc::clone(&active.turn_state));
        if let Some(state) = active_state {
            pending.extend(
                state
                    .lock()
                    .await
                    .pending_input
                    .as_slice()
                    .iter()
                    .map(|entry| entry.input.clone()),
            );
        }
        if let Some(text) = pending.iter().rev().find_map(|input| match input {
            TurnInput::ResponseItem(envelope) => use_text(&envelope.item, server_name),
            TurnInput::UserInput { .. }
            | TurnInput::AgentInput { .. }
            | TurnInput::FunctionCallOutput(_)
            | TurnInput::UserShellContextReady
            | TurnInput::InterAgentCommunication(_) => None,
        }) {
            return Some(text);
        }
        self.clone_history()
            .await
            .raw_items()
            .rev()
            .find_map(|item| use_text(item, server_name))
    }

    pub(crate) async fn mcp_server_would_be_direct_at_session_start(
        self: &Arc<Self>,
        server_name: &str,
    ) -> bool {
        let Some((server_key, binding)) = self.mcp_use_binding(server_name).await else {
            return false;
        };
        let frozen = self
            .mcp_prompt
            .direct_tools
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let direct = match frozen {
            Some(direct) => direct,
            // No declaration has been advertised yet. Status and activation
            // must not materialize or freeze a speculative prompt contract.
            None => return false,
        };
        let current = binding
            .tools()
            .iter()
            .filter(|tool| tool.server_key() == &server_key)
            .map(|tool| (tool.canonical_tool_name().to_string(), tool))
            .collect::<HashMap<_, _>>();
        let direct = direct
            .iter()
            .filter(|(_, frozen)| frozen.tool.server_key() == &server_key)
            .map(|(name, frozen)| (name.clone(), &frozen.tool))
            .collect::<HashMap<_, _>>();
        !current.is_empty() && current == direct
    }

    /// Existing explicit context only covers the exact latest effective inventory.
    /// A prior selection must not suppress a user-requested refresh after reload.
    pub(crate) async fn mcp_server_use_context_is_current(
        self: &Arc<Self>,
        server_name: &str,
    ) -> bool {
        let current = self.current_mcp_server_use_context(server_name).await;
        self.latest_mcp_server_use_context_text(server_name).await
            == use_text(&current.item, server_name)
    }

    async fn current_mcp_server_use_context(
        self: &Arc<Self>,
        server_name: &str,
    ) -> ResponseItemEnvelope {
        let config = self.get_config().await;
        if let Some((server_key, binding)) = self.mcp_use_binding(server_name).await {
            render_inventory(&server_key, &config, Some(&binding))
        } else {
            render_inventory(
                &McpServerKey::unscoped(server_name),
                &config,
                /*binding*/ None,
            )
        }
    }

    async fn mcp_use_binding(
        self: &Arc<Self>,
        server_name: &str,
    ) -> Option<(McpServerKey, Arc<McpBinding>)> {
        self.refresh_mcp_if_dirty().await;
        let runtime = &self.services.mcp_runtime;
        let config = runtime.current_config()?;
        let key = config
            .mcp_server_catalog
            .resolve_server_key(server_name, /*environment_id*/ None);
        let binding = runtime.current_binding_for_call(&key).await?;
        let resolved = binding
            .config()
            .mcp_server_catalog
            .resolve_server_key(server_name, /*environment_id*/ None);
        (key == resolved).then_some((key, binding))
    }

    pub(crate) async fn activate_mcp_server(self: &Arc<Self>, server_name: String) {
        if self
            .mcp_server_would_be_direct_at_session_start(&server_name)
            .await
        {
            return;
        }
        if self.reference_context_item().await.is_none() {
            let mut queued = self.mcp_prompt.first_turn_servers.lock().await;
            if !queued.contains(&server_name) {
                queued.push(server_name);
            }
            return;
        }
        let item = self.current_mcp_server_use_context(&server_name).await;
        if self.latest_mcp_server_use_context_text(&server_name).await
            == use_text(&item.item, &server_name)
        {
            return;
        }
        let Err(items) = self
            .inject_hook_context_if_running(vec![item.item.clone()])
            .await
        else {
            return;
        };
        let turn = self.new_default_turn().await;
        self.record_mcp_use_items(
            turn.model_info(),
            items.into_iter().map(ResponseItemEnvelope::new).collect(),
        )
        .await;
    }

    pub(crate) async fn record_queued_mcp_use(self: &Arc<Self>, step: &StepContext) {
        // Keep admitted names until recording completes. Cancellation at a history
        // or persistence await must leave them available to the next real turn.
        let names = self.mcp_prompt.first_turn_servers.lock().await.clone();
        let mut items = Vec::new();
        let direct = direct_inventory(step.mcp.tools(), &step.tool_router.model_visible_specs());
        for name in &names {
            let key = step
                .mcp
                .config()
                .mcp_server_catalog
                .resolve_server_key(name, /*environment_id*/ None);
            let tools = step
                .mcp
                .tools()
                .iter()
                .filter(|tool| tool.server_key() == &key)
                .collect::<Vec<_>>();
            if !tools.is_empty()
                && tools
                    .iter()
                    .all(|tool| direct.contains_key(&tool.canonical_tool_name().to_string()))
            {
                continue;
            }
            let item = render_inventory(&key, &step.turn.config, Some(&step.mcp));
            if self.latest_mcp_server_use_context_text(name).await != use_text(&item.item, name) {
                items.push(item);
            }
        }
        self.record_mcp_use_items(&step.settings.model_info, items)
            .await;
        self.mcp_prompt
            .first_turn_servers
            .lock()
            .await
            .retain(|name| !names.contains(name));
    }

    pub(crate) async fn record_mcp_use_items(
        &self,
        model_info: &ModelInfo,
        mut items: Vec<ResponseItemEnvelope>,
    ) {
        // Accepted publication is independently driven. An empty retry/abort still
        // waits for the same worker; it never recreates a potentially committed append.
        let permit = super::thread_settings::acquire_persistence_lock(self).await;
        // A cancelled caller may already have dispatched this un-stamped queued
        // inventory. Recheck after the preceding worker's installation.
        {
            let state = self.state.lock().await;
            items.retain(|item| {
                if item.metadata.is_some() || item.item.id().is_some() {
                    return true;
                }
                let ResponseItem::Message { content, .. } = &item.item else {
                    return true;
                };
                let server = content.iter().find_map(|content| match content {
                    ContentItem::InputText { text } => {
                        McpServerUseInstructions::parse_server_name(text)
                    }
                    ContentItem::OutputText { .. }
                    | ContentItem::InputImage { .. }
                    | ContentItem::InputAudio { .. } => None,
                });
                let Some(server) = server else {
                    return true;
                };
                // Only the latest inventory for this server can satisfy a retry.
                // Reverting A -> B -> A must preserve the final accepted A.
                state
                    .history
                    .annotated_items()
                    .iter()
                    .rev()
                    .find(|previous| use_text(&previous.item, &server).is_some())
                    .map(|previous| &previous.item)
                    != Some(&item.item)
            });
        }
        if items.is_empty() {
            return;
        }
        let prepared = super::prepared_history_items::PreparedHistoryItems::new(
            &self.state.lock().await.history,
            items,
            model_info.truncation_policy.into(),
        );
        let rollout_items = prepared.rollout_items();
        let result = match self.dispatch_history_publication(
            permit,
            rollout_items,
            Vec::new(),
            /*acknowledgement*/ None,
            move |state| prepared.install(&mut state.history),
        ) {
            Ok(receiver) => self.publication_result(receiver).await,
            Err(error) => Err(error),
        };
        if let Err(error) = result {
            tracing::error!("failed to publish MCP use context: {error}");
        }
    }

    pub(crate) async fn record_active_mcp_use_before_abort(self: &Arc<Self>, active: &ActiveTurn) {
        let (items, step) = {
            let mut state = active.turn_state.lock().await;
            let pending = state.pending_input.take();
            let (explicit, rest): (Vec<_>, Vec<_>) = pending
                .into_iter()
                .partition(|entry| is_mcp_use_input(&entry.input));
            state.pending_input.append_to_front(rest);
            (explicit, state.last_known_step_context.clone())
        };
        let items = items
            .into_iter()
            .filter_map(|entry| match entry.input {
                TurnInput::ResponseItem(item) => Some(item),
                TurnInput::UserInput { .. }
                | TurnInput::AgentInput { .. }
                | TurnInput::FunctionCallOutput(_)
                | TurnInput::UserShellContextReady
                | TurnInput::InterAgentCommunication(_) => None,
            })
            .collect();
        if let Some(step) = step {
            self.record_mcp_use_items(&step.settings.model_info, items)
                .await;
        } else {
            let turn = self.new_default_turn().await;
            self.record_mcp_use_items(turn.model_info(), items).await;
        }
    }

    pub(crate) async fn active_turn_has_pending_mcp_server_use_boundary(&self) -> bool {
        let state = self
            .active_turn
            .lock()
            .await
            .as_ref()
            .map(|active| Arc::clone(&active.turn_state));
        let Some(state) = state else {
            return false;
        };
        state
            .lock()
            .await
            .pending_input
            .as_slice()
            .iter()
            .any(|entry| is_mcp_use_input(&entry.input))
    }
}

#[cfg(test)]
#[path = "mcp_prompt_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "mcp_prompt_persistence_tests.rs"]
mod persistence_tests;
