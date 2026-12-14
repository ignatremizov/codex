# Configuration

For basic configuration instructions, see [this documentation](https://developers.openai.com/codex/config-basic).

For advanced configuration instructions, see [this documentation](https://developers.openai.com/codex/config-advanced).

For a full configuration reference, see [this documentation](https://developers.openai.com/codex/config-reference).

## Saved Ultra reasoning

Selecting Ultra with Enter in the model picker saves the model and `model_reasoning_effort = "ultra"` for `/new` and future TUI launches. An explicitly selected launch flag, profile setting, or managed default can still take precedence. The picker’s session-only action and inline `/model --reasoning=ultra` apply only to the current session.

Ultra applies to both modes in the active conversation. A separate `plan_mode_reasoning_effort` setting continues to control Plan mode in future conversations.

## HTTP response startup

HTTP Responses requests allow up to two minutes to transmit the request and receive response headers, including requests used for compaction. A provider's shorter `stream_idle_timeout_ms` also shortens this startup deadline. Once headers arrive, the provider's normal stream idle timeout governs gaps between response events.

## Mouse selection and clipboard

To keep mouse selection separate from explicit clipboard copies:

```toml
[tui]
copy_on_select = "never"
right_click_paste = "off"
```

On local X11, released transcript selections still publish to PRIMARY for
middle-click paste. They do not replace CLIPBOARD. Ctrl+Insert, Ctrl+Shift+C,
and Ctrl+C explicitly copy the selection; Ctrl+Insert also copies selected
composer text. `right_click_paste` disables Codex's paste fallback but does not
disable mouse capture or its existing right-click copy gesture.

When running directly in the updated Ghostty fork, Codex opts in to preserving
Ghostty's context menu while handling left-button selection. Its Copy action
sends Ctrl+Insert when Ghostty has no native selection, so Codex copies the
current selection without gutters. Codex releases the opt-in before handing
input to an editor or exiting. It does not opt in through tmux or Zellij,
whose mouse handling remains unchanged.

## Patch edit previews

To show applied patch diffs fully expanded in the fullscreen transcript:

```toml
[tui]
expand_patch_edits = true
```

This defaults to `false`. You can still collapse and expand individual patches
with their disclosure controls. The preference applies to newly applied edits
and loaded history; command output keeps its own preview limits.

## Multi-agent V2 message delivery

Select the representation for new V2 task and message payloads with:

```toml
[features.multi_agent_v2]
message_delivery = "encrypted_with_audit"
```

The accepted values are `encrypted` (provider-opaque payload only), `encrypted_with_audit` (encrypted payload plus a separate readable audit copy), and `plaintext` (one readable payload). Omitting the setting selects `encrypted_with_audit`. Readable audit copies and plaintext messages can contain sensitive task details; encryption of the recipient payload does not protect those local copies.

This setting does not itself enable a different multi-agent runtime or change the selected model. Delivery validation and rendering use the resolved thread policy; existing persisted messages retain their recorded representation rather than being converted on resume.

For model-authored V2 `spawn_agent`, `send_message`, and `followup_task` calls, audit mode requires both a nonempty `message` and a nonempty readable `task_message`. The audit copy is not substituted into the recipient's encrypted model input. The other two modes reject `task_message`; plaintext receives the normal attributed context wrapper once. A host-supplied message explicitly marked as plaintext retains that provenance independently of the configured model-authored delivery mode.

The combined `message` and `task_message` payload is limited to 8192 UTF-8 bytes. Invalid or oversized payloads are rejected before target lookup, restoration, or spawning, rather than silently truncated. Generic tool-argument logs redact message payloads; intentionally readable communication audit records remain available.

For children, `list_agents` exposes the latest accepted readable assignment as `last_task_message`, or `null` when unavailable; the root entry uses `"Main thread"`. A rejected send does not replace the child's assignment; an accepted opaque assignment clears it, and a completion result does not overwrite it. This is current registry metadata, not a promise that the field itself survives a process restart.

## Subagent history inheritance

Model-authored spawns start fresh by default: V1 omits or sets `fork_context = false`,
and V2 omits `fork_turns` or uses `"none"`. V2's omitted (or blank) argument uses
`features.multi_agent_v2.default_fork_turns`, which defaults to `"none"`. Its
configured value accepts `"none"`, `"all"`, or a positive integer string such as
`"2"`; surrounding whitespace is trimmed and the words are case-insensitive.
An explicit nonblank `fork_turns` takes precedence.

Inheriting full or bounded parent history requires user authorization:

```toml
[agents]
allow_history_forks = true

[features.multi_agent_v2]
default_fork_turns = "none"
```

`allow_history_forks` defaults to false. A selected role's config file can set
the same `[agents]` key to true or false; omission inherits the parent setting.
The configured `default` role also applies when `agent_type` is omitted.
Authorization is checked after that role is resolved, so a role can explicitly
deny an otherwise globally allowed fork. This role-local exception projects
only `allow_history_forks`, not arbitrary agent settings or provider/permission
overrides. Configured default-role identity is retained for cold reload, and V1
and V2 restores reapply the saved role's authorization without replacing live
runtime permissions or service-tier authority. When `resume_agent` reopens a
child in the same owning session, omitted model and reasoning options keep
the child's saved values; a role's history authorization does not change them.

Use V1 `fork_context = true` for full history, or V2 `fork_turns = "all"` or a
positive integer string for full or recent-turn context. Selecting a history
default does not grant authorization. These controls apply to model-authored
spawn tools, not explicit user control-plane forks, and do not select Legacy
versus Paginated storage. Child context drops parent-owned runtime notification
fragments while preserving literal user text and the parent's canonical audit.
Numeric counts retain only the requested recent fork turns. They never expand to
full history; after compaction, the selection is limited to turns whose boundaries
remain provable in the current model context. A numeric fork starts at a turn
boundary after the latest surviving compaction checkpoint. It can inherit fewer
turns than requested when the checkpoint contains the earlier turns or their
summary.

`features.multi_agent_v2.preserve_fork_prefix` defaults to true. An authorized
full-history fork retains the parent's initial context for continuity and prompt
cache reuse. This setting does not authorize history inheritance; the selected
role's `allow_history_forks` gate still applies. Numeric recent-turn forks remain
bounded by their requested count.

## Delegation guidance and role capabilities

Configured `features.multi_agent_v2.multi_agent_mode_hint_text` is preserved in full, including intentional empty text. Without that override, the selected reasoning policy chooses bundled explicit-request-only guidance, or proactive guidance for ultra reasoning. Model-catalog delegation metadata does not replace this policy. Catalog root and subagent role text remains a fallback when the corresponding configured role text is absent; configured role text is not rewritten by the composed runtime guidance.

Composed V2 role guidance reports the configured history-fork default and recommends fresh context. Model and reasoning overrides remain independent of history inheritance, but their use requires explicit user, applicable `AGENTS.md`, or skill instructions rather than an inferred preference.

Role-local MCP server registrations merge with the parent's server configuration through the existing constrained configuration and catalog. Managed server identity requirements remain authoritative and can disable an incompatible role registration. This capability does not let a role replace the parent provider, permissions, or notification authority. Cold restoration keeps the captured executor, working directory, workspace roots, and non-permission settings; a remote read-only reduction is accepted only when it is provably within the current owner's authority using the executor's path convention.

## Cross-home fork sources

A fork from an explicit rollout outside the active Codex home copies the source's complete logical history and inherited paginated prefixes into the destination. Readers retain opened source snapshots and original byte/ordinal cutoffs; compression and authorized recovery backups remain read-only sources. Ordinary in-home forks retain their coordinated reference-backed behavior.

Cross-home copies cannot use `attachToSource`: the foreign source has no
attachment parent in the active home. The request fails before copying history
or starting a runtime, including when a local thread happens to share its UUID.

An external source thread UUID does not identify a live parent in the destination home. A coincident local UUID cannot supply its thread instructions, runtime policy, attachment membership, or goal state. Destination configuration and explicitly supplied providers remain authoritative. Goal deferral is supported only for sources in the active home.

Flattening must not invent canonical context evidence by joining records that were separated by source metadata, rollback records, or lineage boundaries. An unsafe copy is rejected without rewriting its source. Existing valid context evidence remains inert history: copied audit records never recreate live queues, reply grants, or pending delivery receipts.

## Explicit subagent model overrides

An explicit spawn model may repeat the model already selected by inherited,
configured-child, or role settings, including a configured provider model absent
from discovery. A different explicit model must still resolve through the model
catalog. Reasoning validation and the existing precedence order are unchanged:
parent settings, configured child defaults, role defaults, then explicit overrides.

A child with inherited history uses its resolved role developer instructions in
ordinary inference and in both local and remote compaction requests. Only the
classified configuration fragments in those requests are adjusted. Managed-policy
fragments, independent client instructions, and canonical audit records are not
rewritten. Private helpers retain their separate instruction contract. Role-file
validation is unchanged, including its rejection of blank developer instructions.

## Steering and interruption

The fork defaults `features.instant_interrupt` to `false`. Steering input is
accepted while a turn is active and included at the next model-request boundary,
allowing the current model response to finish. Set it to `true` to preempt model
responses when new steering input arrives.

The separate `features.code_mode_interrupt` setting defaults to `true` and
terminates active code-mode cells when their turn is interrupted. It does not
enable model-response preemption.

## Unified exec yield windows

`exec_command_timeout_ms` was the fork's default deadline for the legacy
`shell`/`shell_command` tools. It is retired with those handlers, not renamed:
remove it from configurations after promoting from a build that still uses them.
Normal unified exec does not impose a command deadline when its output wait ends;
it returns a session ID for a still-running process. The yield settings below
control output waits, while `user_shell_command_timeout_ms` separately controls
deadlines for human `!`/`/shell` commands. Neither is an equivalent replacement
for the retired key.

When managed requirements prohibit resumable unified exec, a restricted
one-shot fallback can still expose `exec_command` with a per-call `timeout_ms`
and a 10000 ms default deadline. That path terminates the command on timeout;
it does not restore the retired global setting.

The optional `unified_exec_yield_time_ms` and `unified_exec_write_stdin_yield_time_ms` settings control the default time before unified-exec returns an output snapshot when the individual tool call does not provide `yield_time_ms`:

```toml
unified_exec_yield_time_ms = 10000
unified_exec_write_stdin_yield_time_ms = 250
```

Omitting either setting, or setting it to zero, uses the built-in default shown above. A per-call `yield_time_ms` takes precedence over the corresponding configured default, including an explicit zero; the existing platform and minimum-yield clamps still apply. These are output-yield windows, not process deadlines, and do not change command execution timeouts.

Initial `exec_command` waits remain bounded to 5000–30000 ms for a POSIX target, or 10000–30000 ms for a Windows target. The selected executor’s path convention and shell determine the floor, not the operating system hosting the client. Subsequent `write_stdin` calls have a 5000 ms minimum for empty polls and a 250 ms minimum for non-empty writes. Both can request longer waits without an upper cap by default; process exit can return sooner, and interrupting a poll does not terminate its process.

The optional `background_terminal_max_timeout` setting caps **empty polls only**, in milliseconds:

```toml
background_terminal_max_timeout = 300000
```

Omitting this setting leaves requested empty-poll windows uncapped. A configured value below 5000, including zero, is raised to 5000. It does not cap non-empty writes or change the configured default yield window. In particular, omitting a per-call `yield_time_ms` still uses the default 250 ms shown above, raised to 5000 ms for an empty poll—not an indefinite wait for process exit.

Wait countdowns are advisory estimates, not process deadlines. Pauses or scheduling can extend the actual wait, and unrepresentable deadlines have no countdown. Cancelling a poll does not terminate its process. Turn interruption clears the countdown, but an individually cancelled poll without a subsequent visible lifecycle event can retain its estimate until it expires. History replay does not restart countdowns.

## User-shell command timeout

The optional `user_shell_command_timeout_ms` setting controls the maximum runtime of user-shell commands started with `!` or `/shell`:

```toml
user_shell_command_timeout_ms = 3600000
```

When unset, user shell commands run until they finish, are explicitly stopped through `/stop` or the background-terminal API, or the thread shuts down. Interrupting a model turn does not terminate them. A positive configured value enforces a maximum runtime. Setting the configuration value to `0` leaves the command unbounded; an explicit per-request timeout of `0` instead requests immediate timeout.

## Lifecycle hooks

Admins can set top-level `allow_managed_hooks_only = true` in
`requirements.toml` to ignore user, project, and session hook configs while
still allowing managed hooks from requirements and managed config layers. This
setting is only supported in `requirements.toml`; putting it in `config.toml`
does not enable managed-hooks-only mode.

Native agent creation uses the hook name `spawn_agent` and the compatibility
matcher `Agent`, including V2 tools exposed through a configured namespace.
PreToolUse denial prevents admission. MCP tools with the same short name retain
their MCP identity and do not acquire the native matcher alias.

## Connecting to MCP servers

Ranked tool discovery is enabled by default in this fork's JavaScript Code Mode
when the model supports tool search and deferred tools are available.
`features.code_mode_tool_search = false` selects catalog discovery instead.
Tool exclusions, direct-only namespaces, and invocation policy still apply.
Nested search returns `{ tools: [{ name, description }] }`; use the returned name
with `tools[name](arguments)`. Native tool search keeps its Responses wire format.

MCP discovery accepts the complete advertised name, such as
`mcp__calendar__create_event`, alongside the short name and descriptive terms.
Configured namespaces without the `mcp__` prefix use their advertised name too.

Codex can connect to MCP servers configured in `~/.codex/config.toml`. See the configuration reference for the latest MCP server options:

- https://developers.openai.com/codex/config-reference

MCP tools default to serialized calls. To mark every tool exposed by one server
as eligible for parallel tool calls, set `supports_parallel_tool_calls` on that
server:

```toml
[mcp_servers.docs]
command = "docs-server"
supports_parallel_tool_calls = true
```

Only enable parallel calls for MCP servers whose tools are safe to run at the
same time. If tools read and write shared state, files, databases, or external
resources, review those read/write race conditions before enabling this setting.

### Explicit MCP prompt invocation

Set `allow_implicit_invocation = false` on an MCP server to keep its tools out of the default direct tool declarations. The server remains enabled, and permitted tools remain available through deferred discovery, search, and calls. This is a prompt-exposure setting, not an authorization control.

```toml
[mcp_servers.docs]
command = "docs-server"
allow_implicit_invocation = false
```

Use `/mcp use docs` to add that server's complete current tool inventory, including schemas and metadata, to subsequent context in the selected thread. Activation first reloads that thread's MCP configuration from the latest files while preserving its session overrides, managed restrictions, and environment bindings. A server added after the thread started can therefore be activated without restarting the TUI or refreshing every loaded thread. The command preserves the case of the configured server name and trims surrounding whitespace. Existing MCP server-name validation still applies. Configuration and RPC failures show their underlying cause in the TUI.

When `/mcp verbose` lists the same name under multiple environments, use `/mcp use docs --environment <id>` to select one registration. Each registration has its own inventory and activation history. Omitting the environment keeps the name-only selection.

Explicit use adds context forward without rewriting earlier messages or promoting tools into the frozen non-Apps direct tool contract. It never starts a model turn by itself. Before the first user turn, the request is queued; during an active turn, insertion waits for a safe input boundary. Each distinct accepted inventory block survives compaction in order. Inventories are deliberately complete and can be large, so invoke only the servers whose details you want in model context.

Repeating `/mcp use docs` is a no-op when its latest explicit inventory still matches the current one. After an MCP catalog reload changes that inventory, repeat the command to append the new complete inventory. Returning to a previously seen inventory also appends it when the latest block differs; earlier blocks are retained as history.

The default is `true`. Non-Apps direct declarations are frozen from ready inventory when the model first sees tools; Apps remain turn-scoped. Status checks, prewarming, and activation queries do not themselves freeze the direct contract. Configuration reload and runtime permissions remain authoritative for calls regardless of an older visible declaration or context block. Enterprise-authenticated declarations are withdrawn when their access is revoked; this does not remove prior calls from history.

Executor and selected-plugin servers ready for that first sampling request use their resolved thread-scoped catalog policy too. A plugin mention can require startup without overriding `allow_implicit_invocation = false`; once the direct contract is frozen, later discovery does not add declarations to it.

The frozen contract covers direct model declarations, not the callable Code Mode inventory. In Code Mode-only sessions, MCP tools remain available to later cells even though the first sampling request advertises no direct MCP declarations.

## MCP tool approvals

Codex stores approval defaults and per-tool overrides for custom MCP servers
under `mcp_servers` in `~/.codex/config.toml`. Set
`default_tools_approval_mode` on the server to apply a default to every tool,
and use per-tool `approval_mode` entries for exceptions:

```toml
[mcp_servers.docs]
command = "docs-server"
default_tools_approval_mode = "approve"

[mcp_servers.docs.tools.search]
approval_mode = "prompt"
```

The TUI's `codex_tui` server offers **Allow**, **Allow for this session**, **Always
allow**, and **Cancel** for `create_thread`, `send_message_to_thread`, and
`fork_thread`. Its remaining tools, including managed worktree tools when
available, already run without a permission prompt. Each saved allowance applies
to that tool across target tasks; it does not authorize the other prompted tools.

Choosing **Always allow** for a session-provided server saves only the permission
in the user configuration, so it survives TUI and app-server restarts without
retaining a temporary server address or credentials:

```toml
[mcp_tool_approvals.codex_tui]
send_message_to_thread = true
```

Remove an entry or set it to `false` to revoke the saved choice for new or
resumed sessions. A permission already remembered in a running session lasts
until that session ends. Explicit `prompt` and `writes` modes still require
approval, and strict automatic review remains authoritative. Configured servers
and plugins continue storing their allowances with their existing tool settings.

## Apps (Connectors)

Use `$` in the composer to insert a ChatGPT connector; the popover lists accessible
apps. The `/apps` command lists available and installed apps. Connected apps appear first
and are labeled as connected; others are marked as can be installed.

Codex stores "never show again" choices for tool suggestions in `config.toml`:

```toml
[tool_suggest]
disabled_tools = [
  { type = "plugin", id = "slack@openai-curated" },
  { type = "connector", id = "connector_google_calendar" },
]
```

## Editing earlier prompts

The TUI edits an earlier prompt in place by default. To preserve the source conversation and reopen the selected prompt as an editable draft on a new branch instead, enable:

```toml
[features]
fork_prompt_edits = true
```

The branch retains history before the selected prompt. Creating it does not submit the draft or automatically continue a goal, and it does not undo filesystem changes. This option also works when editing an existing Legacy session; it does not change that session's stored history mode.

Inherited canonical prompts remain editable even when the fork's session header appears after them. Replayed copies are matched by turn and item identity, not prompt text, so identical text in different prompts remains independently selectable. Source-less optimistic prompts still belong to their current session. Trimming a confirmed edit preserves the latest session header without reviving an older copy of a removed prompt.

In-place editing also follows the session's actual stored history mode: Paginated sessions use `thread/revert`, and Legacy sessions use guarded `thread/rollback`. Selection is tied to canonical user-message identity; an incomplete or ambiguous old transcript must be refreshed before editing. Selecting a steer retains the user messages, assistant replies, and tool activity preceding that prompt in the same turn. The selected steer and everything after it are removed, and the steer opens as an editable draft. The same boundary applies to source-preserving prompt forks. Steer edits require a server advertising support for prompt item boundaries; an older server leaves history untouched and preserves the draft.

Live prompts in Legacy sessions remain editable without restarting the TUI. If replay assigns a different item ID, the TUI resolves the prompt through its unique saved submission ID in the same turn. The mutation uses the canonical replay boundary; missing or ambiguous submissions are rejected without falling back to matching prompt text.

The draft is not automatically submitted. If a Legacy mutation or its refresh has an uncertain outcome, or a Paginated steer edit commits but its refresh fails, the TUI preserves the draft and keeps that conversation read-only for the current TUI process, including after switching away and back. A failed refresh releases the temporary input barrier even when the connection drops or times out. Navigation, copying, other conversations, and quitting remain available. Save the draft before quitting, then reopen the conversation in a new Codex process for canonical recovery. The TUI never repeats the mutation automatically.

## TUI status line Codex home

Select `codex-home` in `/status-line` to distinguish local Codex homes in the footer. This item is optional and does not change the default status line. It uses the basename of the TUI's resolved Codex home directory, with one leading dot removed: `.codex-office` displays as `codex-office`, and `.codex` as `codex`. It does not derive a name from a shell wrapper or command alias. When connected to a remote app-server, this still identifies the local TUI's home, not the remote server's home or rollout storage.

You can also add `"codex-home"` to your existing `tui.status_line` list:

```toml
[tui]
status_line = ["codex-home", "model-with-reasoning", "context-remaining"]
```

`/status` shows the full resolved local Codex home. Use `/rollout-path` to print the current rollout path reported by the app-server as a standalone plain-text line, outside the status box. With a remote app-server, this path belongs to the server and need not exist on the TUI machine; an unavailable path is reported explicitly.

Select `auth-profile` in `/status-line` to show the credential profile used by the connected runtime, such as `codex` or `codex-office`. Embedded sessions use the selection captured at startup. Shared sessions use metadata read from the actual server connection; the item is omitted when an older remote server does not provide that metadata. This does not replace `codex-home`, which continues to identify the local TUI's home.

For example, one home can retain the same configuration and sessions while the status line distinguishes credential files:

```toml
[tui]
status_line = ["codex-home", "auth-profile", "model-with-reasoning"]
```

Eligible local launches enable `features.daemon_auto_start` by default and may start a matching profile-scoped daemon using the captured launch options. Set it to `false` to disable automatic starts, or use `--no-daemon` for an embedded session. Socket discovery itself checks only an already-running matching server and verifies its home and auth profile before use. When discovery cannot find a compatible matching server, startup uses an embedded runtime; an explicitly selected local server fails instead. Reconnecting an existing session never switches to another runtime on a profile mismatch. `CODEX_AUTH_FILE` cannot select credentials on a remote WebSocket server: configure the selection on that server and omit the local selector. Ephemeral credential storage remains process-local and does not reuse a local server, including through an explicit local socket. The explicit `--remote unix://` alias resolves to the selected profile's socket after configuration is loaded. A concrete `--remote unix://PATH` is used exactly as supplied and must pass the same home/profile verification.

Normal resume appends to the existing rollout: sessions do not move into a new `sessions/YYYY/MM/DD` directory each day. The dated path is selected when a rollout is created. Operations such as paginated revert can create a replacement rollout for the same thread, and archive/unarchive can move it, so use the current reported path rather than reconstructing one from the thread's creation date.

## V1 agent discovery

V1 agent discovery is opt-in:

```toml
[tools.list_agents]
enabled = true
```

The owning root's setting controls `list_agents` for its current and future agents, including depth-limited children. Omission or an empty table leaves discovery disabled. Send permissions do not enable discovery, and listing does not resume threads or subscribe to responses. Results default to loaded agents; optional status and task-path filters are applied before pagination. Human `/agent` inspection remains available independently.

See [V1 attribution and task paths](./multi-agent-v1-attribution-and-task-paths.md) for assignment labels, adoption, and compact message attribution.

## Agent role instruction files

A configured role may also set `model_instructions_file`. Relative paths are resolved from the role TOML directory, and the non-empty file replaces inherited base instructions for new and resumed agents using that role. The role's `developer_instructions` remain a separate developer message. An explicit spawn model override changes the model without discarding the selected role's base instructions.

## Custom instructions on a shared app-server

New interactive threads created through `codex --remote unix:// -p <profile>` use the TUI's resolved custom base instructions and developer instructions. An explicit `-c 'model_instructions_file="/path/to/base.md"'` follows the same instruction-loading path. The TUI sends resolved content through the existing `thread/start` instruction fields, not a client-local filename for the server to reopen.

Custom base instructions retain custom provenance; catalog-derived base text is not forwarded as a custom replacement. Developer instructions remain separate, with terminal visualization guidance appended only when that feature is enabled. These overrides configure the new thread, not the shared daemon or other threads.

This is not unrestricted forwarding of an entire local profile. Authentication, provider definitions, and server/environment-owned configuration remain subject to the existing remote configuration boundary. Attaching to a loaded thread continues to preserve its settings; this change does not add profile-based instruction replacement on resume.

## Notify

`notify` is deprecated and will be removed in a future release. Existing configurations still work for compatibility, but new automation should use lifecycle hooks instead.

Codex can run a legacy notification command when the agent finishes a turn. See the configuration reference for the latest notification settings:

- https://developers.openai.com/codex/config-reference

When Codex knows which client started the turn, the legacy notify JSON payload also includes a top-level `client` field. The TUI reports `codex-tui`, and the app server reports the `clientInfo.name` value from `initialize`.

## JSON Schema

The generated JSON Schema for `config.toml` lives at `codex-rs/core/config.schema.json`.

## Background terminal waits

Pass `wait_until_exit: true` to `write_stdin` to wait without a yield deadline until that process exits. In that mode `yield_time_ms` is ignored, including the configured maximum poll window. New turn input or explicit cancellation ends the wait and returns control without terminating the background process; omitting the field or passing `false` preserves the bounded polling behavior.

## SQLite State DB

Codex stores the SQLite-backed state DB under `sqlite_home` (config key), falling
back to the `CODEX_SQLITE_HOME` environment variable and then `CODEX_HOME`.
The default does not change with the sandbox mode. Managed requirements can
constrain this location; conflicting environment values produce a startup warning.

## Custom CA Certificates

Codex can trust a custom root CA bundle for outbound HTTPS and secure websocket
connections when enterprise proxies or gateways intercept TLS. This applies to
login flows and to Codex's other external connections, including Codex
components that build reqwest clients or secure websocket clients through the
shared `codex-http-client` CA-loading path and remote MCP connections that use it.

Set `CODEX_CA_CERTIFICATE` to the path of a PEM file containing one or more
certificate blocks to use a Codex-specific CA bundle. If
`CODEX_CA_CERTIFICATE` is unset, Codex falls back to `SSL_CERT_FILE`. If
neither variable is set, Codex uses the system root certificates.

`CODEX_CA_CERTIFICATE` takes precedence over `SSL_CERT_FILE`. Empty values are
treated as unset.

The PEM file may contain multiple certificates. Codex also tolerates OpenSSL
`TRUSTED CERTIFICATE` labels and ignores well-formed `X509 CRL` sections in the
same bundle. If the file is empty, unreadable, or malformed, the affected Codex
HTTP or secure websocket connection reports a user-facing error that points
back to these environment variables.

## TUI

The model-facing `compact` tool is enabled by default. Set `tools.compact.enabled = false` to
disable that tool while retaining the user's `/compact` command. Temporary structured requests
such as recap and title generation disable it alongside their other tools.

Hide the compacted prompt output after `/compact`:

```toml
[tui]
show_compact_summary = false
```

When unset, the transcript includes the compacted prompt when available (otherwise just the summary).

Local compaction requests have a 15-minute response deadline and cap generated output at half of
the model context window. Local summaries also retain bounded session metadata, including the
session ID, rollout path, user-turn count, and recent-turn coverage. These limits describe local
compaction only; remote V2 compaction has its own server-side behavior.

## Remote compaction handoff

Remote compaction captures one conversation boundary. The provider creates the checkpoint used for subsequent turns and resume. In parallel, Codex asks an isolated helper to generate a display summary. The helper makes a separate model request and can consume additional tokens. Neither its output nor the optional comparison enters the conversation sent on subsequent turns.

`compact_prompt` replaces the entire default handoff request, including its scope and privacy wording. It is the last message after the captured input. You can also use `experimental_compact_prompt_file` if `compact_prompt` is unset. These settings also apply to standalone local compaction. Remote V2 continues to receive its own compaction trigger.

By default, `remote_compaction_handoff_visible_only = true` sends user text, public assistant answers and short excerpts from eligible commands, file changes, MCP results and agent updates. Excerpts have a combined 12 KiB limit across up to 64 entries. Commentary, presentation-only commands, private agent context and raw media stay out of this summary request. On resume, activity coverage depends on the saved thread.

Set `remote_compaction_handoff_visible_only = false` to use the conversation prepared for Remote V2, including commentary. The helper replaces the compaction trigger with one developer message containing the handoff request. On the same model it preserves the order and IDs of historical items and client tool declarations for prompt caching. Tool execution stays disabled. Choosing another model, omitting input categories, or using hosted tools can change the prefix. Cache hits and costs depend on the provider. The helper skips automatic compaction even near the usual threshold. The provider's context limit still applies.

Set `remote_compaction_reconcile = true` to make one additional comparison after both the checkpoint and the display summary succeed. This sends the installed checkpoint, retained context up to that checkpoint, and the original summary to an isolated helper using the continuing model, **even when the first summary is visible-only**. The entry stays pending until the comparison finishes. The report appears below the original summary in one update. It describes differences the model can identify and cannot certify the encrypted checkpoint's verbatim contents. If comparison fails, the update includes the original summary and an unavailable notice. A nonblank `remote_compaction_reconciliation_prompt` replaces the entire comparison request without enabling it.

For example, to compare against the checkpoint using the prepared conversation, put the root options before any TOML tables.

```toml
remote_compaction_handoff_visible_only = false
remote_compaction_reconcile = true
# compact_prompt = "Summarize only the current objective, constraints, actions and open work."
# remote_compaction_reconciliation_prompt = "List material additions, corrections and unsupported claims."

[remote_compaction_handoff_input]
prior_checkpoints = true
agent_messages = true
developer_instructions = true
tool_results = true
media = true
```

Each category defaults to `true`. Set one to `false` to omit that category from the prepared summary input and the comparison's retained history. Agent and tool switches also control visible activity excerpts. Omitted tool outputs keep their call pairing. The comparison always receives the newly accepted checkpoint. These switches cannot remove facts already quoted in other text or encoded inside an included checkpoint. Review what the helper can see before sharing saved summaries.

The thread can continue as soon as the provider checkpoint is installed. While the summary is pending, the original compaction entry shows an indicator. Its text or failure appears on that entry even if another turn has since completed. The rollout records the update with the original turn and item IDs so the transcript can display it at the compaction on replay.

Set the top-level `remote_compaction_handoff_model` to choose the display-summary model. When unset or blank, it uses the current turn's model. Explicit model slugs can be used before they appear in the discovery catalog. `remote_compaction_handoff_fallback_model` selects a second model for eligible failures such as empty output. Its default is `gpt-5.6-luna` when available and different from the primary model. Setting both options to the same model disables fallback.

Each helper attempt has a 15-minute startup and inference deadline. Fallback waits for the previous helper to terminate. The helper prefers low reasoning when supported and runs with tools, extensions, and environment access disabled.

Completed compaction records also include the skill names in the latest model-visible inventory in the installed history. Older records without an inventory display an empty list. `tui.show_compact_summary` controls whether the TUI displays the summary text.

Remote V2 rollout checkpoints store the provider's checkpoint output-token count in `compaction_summary_tokens` when the service reports it. The display helper accounts for its own request separately. Older checkpoints and local compaction can omit this field.

## Command output previews

`tui.command_output_preview_lines` limits inline agent/tool command output and `/ps` previews to 30 screen rows by default. `tui.user_shell_output_preview_lines` independently limits user-shell output to 50 rows. Truncated previews retain a head and tail where space permits, with an omission row; command text is not shortened.

Command previews and expanded transcripts show shell statements on separate rows at semicolon separators. Quoted text, substitutions and arithmetic loop headers stay together. Literal, quoted Node stdin heredocs also use JavaScript colors and statement breaks, preserving strings, regex literals, templates and comments. These are display breaks: selection and copying retain the original command, as do raw history exports and executed tool arguments. Unknown syntax and commands beyond the syntax highlighter's size limits keep their original wrapping.

These are local TUI presentation settings: live command cells and reconstructed
history use the same local limits, even when the connected server has different
configuration values.

Set either value to `0` to display all retained output. These are client-local presentation settings: they do not change command execution, captured output, or the existing bounded live-output storage. The detailed transcript retains all available output and reports any storage-level omissions separately from omitted display rows.

Unified exec releases its redundant completion transcript buffer when a successful or
failed terminal result takes ownership of that output. Uncollected output remains
available to later `write_stdin` polls, and completed command output remains in history.

Subagent prompt and response previews are configured independently:

```toml
[tui]
agent_prompt_preview_lines = 50
agent_response_preview_lines = 0
```

Prompt previews default to 50 wrapped display rows; response previews default to unlimited (`0`). The limits apply to wrapped detail rows, including an omission marker, but exclude the preview title and status line. They affect presentation only. Complete prompt and response content remains available in canonical history and full transcript exports; ordinary replay uses the same presentation caps.
Set any value to `0` to show all retained output for that category in the main TUI. Agent prompt previews apply to rendered rows from subagent spawn/input prompts, and agent response previews apply to rendered rows from subagent output, attributed agent input, and presentation-only peer copies. The default response preview is unlimited (`0`); finite settings affect normal history only, while Full transcripts retain complete payloads.

## Thread naming

Thread naming is on demand. `/rename` opens an editable name prompt and requests a suggestion from the recent conversation; sending a normal message does not launch title generation. A suggestion is not saved until you confirm the name. Existing names and manual renames remain authoritative, and canceled or stale suggestions cannot overwrite another prompt.

Set `tui.rename_prompt` to replace the default naming instructions. For example:

```toml
[tui]
rename_prompt = "Generate a concise kebab-case task name using lowercase words separated by hyphens, such as fix-login-timeout. Do not use spaces, quotes, or trailing punctuation."
```

Omitting the setting or leaving it blank uses the default sentence-style suggestions. Custom instructions still receive the recent conversation, and suggestions remain limited to 36 characters. The instructions are a client-local preference loaded at TUI startup or local settings reload.

## TUI notification previews

The following `[tui]` settings limit notification previews by Unicode grapheme clusters. The agent-turn limit applies to both desktop and ambient-pet previews; the execution-approval and user-input limits apply to their respective desktop notification categories:

```toml
[tui]
agent_notification_preview_graphemes = 200
exec_approval_notification_preview_graphemes = 30
user_input_notification_preview_graphemes = 30
```

These defaults apply when the settings are omitted. A value of `0` produces an empty preview where a preview is available. The `user-input-requested` notification filter is independent from `plan-mode-prompt` and `async-question`; notification enablement, focus, priority, and coalescing policies are unchanged.

## Diff backgrounds

The `[tui]` `diff_background` setting controls insert/delete line backgrounds: `auto` (the default) uses adaptive palette colors with active syntax-theme scope overrides, `off` disables content backgrounds, `theme` uses the same adaptive/theme-scope behavior, and `custom` uses the configured `diff_add_bg`/`diff_del_bg` colors when each value is valid.

```toml
[tui]
diff_background = "custom"
diff_add_bg = "#213A2B"
diff_del_bg = "#4A221D"
```

Custom colors must be six-digit `#RRGGBB` values. Invalid or omitted colors fall back independently to the adaptive palette. These are client-local presentation settings: they follow TUI preference reloads, do not alter stored diff content, and ANSI-16 terminals continue to use foreground-only styling. Existing light-theme line-number gutter styling is separate; when a line has no content fill, its gutter also stays unfilled.

## Notices

Codex stores "do not show again" flags for some UI prompts under the `[notice]` table.

To suppress the optional Daybreak/account-security setup reminder across launches:

```toml
[notice]
hide_security_setup_notice = true
```

This client-local preference skips the reminder fetch and hides its banner, including late results and reminders inherited during thread navigation. It applies to all accounts using this configuration. Omitting the setting or setting it to `false` preserves the default reminder behavior. It does not change account security, Daybreak eligibility, security requirements, or unrelated warnings and usage notices. Restart Codex after changing the setting; Esc only dismisses the banner for the current run.

## Plan mode defaults

`plan_mode_reasoning_effort` lets you set a Plan-mode-specific default reasoning
effort override. When unset, Plan mode uses the built-in Plan preset default
(currently `medium`). When explicitly set (including `none`), it overrides the
Plan preset. The string value `none` means "no reasoning" (an explicit Plan
override), not "inherit the global default". There is currently no separate
config value for "follow the global default in Plan mode".

## Editable dictation and realtime voice

The fork's optional `features.voice_transcription` enables plain-text dictation into the TUI composer. It is separate from `/voice`, which starts or stops upstream's live realtime WebRTC conversation. Dictation does not submit the resulting text automatically. See [Editable composer dictation](dictation.md) for authentication, shortcuts, and recording behavior.

## Realtime start instructions

`experimental_realtime_start_instructions` supplies a fallback override for the
realtime start instructions included in prompt history. Explicit start instructions
attached to the active realtime conversation take precedence. This config setting
does not change websocket backend prompt settings or the realtime end/inactive
message.

## Quit shortcuts

The built-in double-press quit shortcut is disabled. Ctrl+C first respects active
views and composer cancellation; otherwise it interrupts cancellable work or
requests exit when idle. Ctrl+D requests exit only with an empty composer and no
active modal or popup. Daemon-backed running tasks have additional exit choices.
See [Exit and shutdown flow](exit-confirmation-prompt-design.md) for ownership,
cleanup, and timeout boundaries.

## Commit attribution

Codex can add a [git trailer](https://git-scm.com/docs/git-interpret-trailers) to
generated commit messages so commits make Codex's involvement explicit. This
behavior is gated by the `codex_git_commit` feature flag; the top-level
`commit_attribution` setting is only used when that feature is enabled.

Add the following to `~/.codex/config.toml`:

```toml
commit_attribution = "Codex <noreply@openai.com>"

[features]
codex_git_commit = true
```

When enabled, Codex appends a `Co-authored-by:` trailer using the configured
attribution value. If `commit_attribution` is omitted, Codex uses
`Codex <noreply@openai.com>`. Set `commit_attribution = ""` to disable the
trailer while leaving the feature flag enabled.

## OpenTelemetry Trace Metadata

Codex can add static OpenTelemetry span attributes to exported trace spans and
static W3C tracestate fields to propagated trace context:

```toml
[otel.span_attributes]
"example.trace_attr" = "enabled"

[otel.tracestate.example]
alpha = "one"
beta = "two"
```

Nested `otel.tracestate` tables are encoded as semicolon-separated `key:value`
fields inside the named tracestate member. If propagated trace context already
has the named member, Codex upserts configured fields and preserves other fields
in that member. This config shape does not support setting opaque tracestate
member values. Invalid trace metadata entries are ignored during config load and
reported as startup warnings.
