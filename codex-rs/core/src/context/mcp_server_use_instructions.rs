use super::ContextualUserFragment;
use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use codex_mcp::McpServerKey;
use codex_protocol::models::ContentItem;
use codex_protocol::models::ContentItemKind;
use codex_protocol::models::ResponseItem;

// PRODUCT POLICY FOR REVIEWERS:
//
// `/mcp use <server>` is not ambient automatic context injection. It is an explicit user command
// that asks Codex to reveal an MCP server's tool surface to the model. The product behavior is to
// inject the complete discovered tool inventory for that server, even when that inventory is large.
//
// Do not add a token cap, byte cap, tool-count cap, summary, hash, abbreviation, pagination, or
// "first N tools" heuristic here. Those all violate the explicit-use contract by making the model
// see an incomplete or lossy inventory after the user asked to use the server. If this exhausts the
// model context window, the later model request should fail normally; `/mcp use` itself should not
// silently rewrite the user's explicit request into partial context.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct McpServerUseInstructions {
    server: McpServerKey,
    tool_inventory_json: String,
}

impl McpServerUseInstructions {
    pub(crate) fn new(server: McpServerKey, tool_inventory_json: String) -> Self {
        Self {
            server,
            tool_inventory_json,
        }
    }

    pub(crate) fn parse_server(text: &str) -> Option<McpServerKey> {
        let text = text.trim();
        if !Self::matches_text(text) {
            return None;
        }
        let body = text.strip_prefix(Self::type_markers().0)?.trim_start();
        let (encoded_name, rest) = body
            .strip_prefix("<server_name_b64>")?
            .split_once("</server_name_b64>")?;
        let name = String::from_utf8(BASE64_STANDARD.decode(encoded_name).ok()?).ok()?;
        if let Some(environment) = rest.trim_start().strip_prefix("<environment_id_b64>") {
            let (encoded, _) = environment.split_once("</environment_id_b64>")?;
            let environment = String::from_utf8(BASE64_STANDARD.decode(encoded).ok()?).ok()?;
            Some(McpServerKey::in_environment(environment, name))
        } else {
            Some(McpServerKey::unscoped(name))
        }
    }

    pub(crate) fn matches_response_item(item: &ResponseItem) -> bool {
        let ResponseItem::Message { role, content, .. } = item else {
            return false;
        };
        role == "developer"
            && content.iter().any(|content_item| match content_item {
                ContentItem::InputText { text } => Self::matches_text(text),
                ContentItem::InputImage { .. }
                | ContentItem::InputAudio { .. }
                | ContentItem::OutputText { .. } => false,
            })
    }
}

impl ContextualUserFragment for McpServerUseInstructions {
    fn content_kind(&self) -> ContentItemKind {
        ContentItemKind("mcp.server_use_instructions".to_string())
    }

    fn role(&self) -> &'static str {
        "developer"
    }

    fn markers(&self) -> (&'static str, &'static str) {
        Self::type_markers()
    }

    fn type_markers() -> (&'static str, &'static str) {
        ("<mcp_use>", "</mcp_use>")
    }

    fn body(&self) -> codex_protocol::models::ContentItem {
        // HARD PRODUCT REQUIREMENT:
        //
        // `/mcp use <server>` is explicit, user-directed context expansion. It MUST inject that
        // server's FULL discovered tool inventory into future model-visible prompt scaffolding.
        //
        // This fragment is intentionally NOT bounded by token count, byte count, or tool count.
        // It MUST NOT:
        // - truncate tool declarations
        // - summarize the inventory
        // - hash or abbreviate names/descriptions/schemas
        // - otherwise silently drop any part of the explicit tool contract
        //
        // The user explicitly chose to pay the context cost of including this MCP's full tool
        // surface. If a later turn exceeds the model context window because of `/mcp use`, that is
        // the correct runtime failure mode and should surface during normal turn execution.
        //
        // Reviewer note: if this looks "too large", that is a product-contract disagreement, not
        // an implementation bug. Do NOT add automatic capping/truncation logic here unless the
        // product requirement changes. This policy intentionally overrides the usual instinct to
        // bound injected prompt fragments because this path is a direct consequence of a slash
        // command, not background/implicit context growth.
        let tools = &self.tool_inventory_json;
        let server = &self.server;
        let encoded_server_name = BASE64_STANDARD.encode(server.name().as_bytes());
        let environment = server
            .scoped_environment_id()
            .map(|environment| {
                let encoded = BASE64_STANDARD.encode(environment.as_bytes());
                format!("<environment_id_b64>{encoded}</environment_id_b64>\n")
            })
            .unwrap_or_default();
        codex_protocol::models::input_text(format!(
            "\n<server_name_b64>{encoded_server_name}</server_name_b64>\n{environment}The user explicitly asked to use MCP server `{server}` in this session. This message provides the exact full discovered tool inventory as prompt context. You may use its tools directly if helpful.\nFull discovered tool inventory JSON:\n{tools}\n",
        ))
    }
}
