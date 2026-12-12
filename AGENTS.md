# Rust/codex-rs

In the codex-rs folder where the rust code lives:

- Crate names are prefixed with `codex-`. For example, the `core` folder's crate is named `codex-core`
- When using format! and you can inline variables into {}, always do that.
- Install any commands the repo relies on (for example `just`, `rg`, or `cargo-insta`) if they aren't already available before running instructions here.
- Never add or modify any code related to `CODEX_SANDBOX_NETWORK_DISABLED_ENV_VAR` or `CODEX_SANDBOX_ENV_VAR`.
  - You operate in a sandbox where `CODEX_SANDBOX_NETWORK_DISABLED=1` will be set whenever you use the `shell` tool. Any existing code that uses `CODEX_SANDBOX_NETWORK_DISABLED_ENV_VAR` was authored with this fact in mind. It is often used to early exit out of tests that the author knew you would not be able to run given your sandbox limitations.
  - Similarly, when you spawn a process using Seatbelt (`/usr/bin/sandbox-exec`), `CODEX_SANDBOX=seatbelt` will be set on the child process. Integration tests that want to run Seatbelt themselves cannot be run under Seatbelt, so checks for `CODEX_SANDBOX=seatbelt` are also often used to early exit out of tests, as appropriate.
- Always collapse if statements per https://rust-lang.github.io/rust-clippy/master/index.html#collapsible_if
- Always inline format! args when possible per https://rust-lang.github.io/rust-clippy/master/index.html#uninlined_format_args
- Use method references over closures when possible per https://rust-lang.github.io/rust-clippy/master/index.html#redundant_closure_for_method_calls
- Avoid bool or ambiguous `Option` parameters that force callers to write hard-to-read code such as `foo(false)` or `bar(None)`. Prefer enums, named methods, newtypes, or other idiomatic Rust API shapes when they keep the callsite self-documenting.
- When you cannot make that API change and still need a small positional-literal callsite in Rust, follow the `argument_comment_lint` convention:
  - Use an exact `/*param_name*/` comment before opaque literal arguments such as `None`, booleans, and numeric literals when passing them by position.
  - A method's sole non-self argument is exempt when the method and parameter names match, such as `.enabled(false)` for `fn enabled(&self, enabled: bool)`.
  - Do not add these comments for string or char literals unless the comment adds real clarity; those literals are intentionally exempt from the lint.
  - The parameter name in the comment must exactly match the callee signature.
  - You can run `just argument-comment-lint` to run the lint check locally. This is powered by Bazel, so running it the first time can be slow if Bazel is not warmed up, though incremental invocations should take <15s. Most of the time, it is best to update the PR and let CI take responsibility for checking this (or run it asynchronously in the background after submitting the PR). Note CI checks all three platforms, which the local run does not.
- When possible, make `match` statements exhaustive and avoid wildcard arms.
- Newly added traits should include doc comments that explain their role and how implementations are expected to use them.
- Discourage both `#[async_trait]` and `#[allow(async_fn_in_trait)]` in Rust traits.
  - Prefer native RPITIT trait methods with explicit `Send` bounds on the returned future, as in `3c7f013f9735` / `#16630`.
  - Preferred trait shape:
    `fn foo(&self, ...) -> impl std::future::Future<Output = T> + Send;`
  - Implementations may still use `async fn foo(&self, ...) -> T` when they satisfy that contract.
  - Do not use `#[allow(async_fn_in_trait)]` as a shortcut around spelling the future contract explicitly.
- When writing tests, prefer comparing the equality of entire objects over fields one by one.
- Do not add tests for values that are statically defined.
- Do not add negative tests for logic that was removed.
- When making a change that adds or changes an API, ensure that the documentation in the `docs/` folder is up to date if applicable.
- Prefer private modules and explicitly exported public crate API.
- If you change `ConfigToml` or nested config types, run `just write-config-schema` to update `codex-rs/core/config.schema.json`.
- When working with MCP tool calls, prefer using `codex-rs/codex-mcp/src/mcp_connection_manager.rs` to handle mutation of tools and tool calls. Aim to minimize the footprint of changes and leverage existing abstractions rather than plumbing code through multiple levels of function calls.
- When working with MCP server registrations or plugin MCP config, route contributions through `codex-rs/codex-mcp/src/catalog.rs` and parse plugin config with `codex-rs/codex-mcp/src/plugin_config.rs`. Keep config, compatibility, plugin, and extension registrations in the catalog instead of adding parallel maps, and keep registrations thread-scoped when they depend on thread environments.
- When working with executor-owned plugin or skill resources, resolve them through `codex-rs/plugin/src/provider.rs` and `codex-rs/core-plugins/src/provider.rs`, preserving the owning `environment_id` and resource authority. Do not convert remote resources to host paths except at an explicit current-host boundary.
- When touching executor filesystem APIs or remote environment file access, use `codex_utils_path_uri::PathUri` and `ExecutorFileSystem` APIs. Keep URI segment operations in `PathUri` (`join`, `parent`, `basename`) and do not reintroduce exec-server `fs/join`/`fs/parent` RPCs or host `PathBuf` assumptions across environment boundaries.
- Do not call `reset_client_session` unnecessarily; let the incremental check logic decide whether to reuse the previous request.
- If you change Rust dependencies (`Cargo.toml` or `Cargo.lock`), run `just bazel-lock-update` from the
  repo root to refresh `MODULE.bazel.lock`, and include that lockfile update in the same change. CI
  verifies lockfile drift.
- Bazel does not automatically make source-tree files available to compile-time Rust file access. If
  you add `include_str!`, `include_bytes!`, `sqlx::migrate!`, or similar build-time file or
  directory reads, update the crate's `BUILD.bazel` (`compile_data`, `build_script_data`, or test
  data) or Bazel may fail even when Cargo passes.
- Do not create small helper methods that are referenced only once.
- For tracing async work, instrument the function or method definition with
  `#[tracing::instrument(...)]` instead of attaching spans to futures with
  `.instrument(...)` at call sites. Before adding instrumentation, check whether the callee—or
  the implementation method it immediately delegates to—is already instrumented.
- Avoid large modules:
  - Prefer adding new modules instead of growing existing ones.
  - Target Rust modules under 500 LoC, excluding tests.
  - If a file exceeds roughly 800 LoC, add new functionality in a new module instead of extending
    the existing file unless there is a strong documented reason not to.
  - This rule applies especially to high-touch files that already attract unrelated changes, such
    as `codex-rs/tui/src/app.rs`, `codex-rs/tui/src/bottom_pane/chat_composer.rs`,
    `codex-rs/tui/src/bottom_pane/footer.rs`, `codex-rs/tui/src/chatwidget.rs`,
    `codex-rs/tui/src/bottom_pane/mod.rs`, and similarly central orchestration modules.
  - When extracting code from a large module, move the related tests and module/type docs toward
    the new implementation so the invariants stay close to the code that owns them.
  - Avoid adding new standalone methods to `codex-rs/tui/src/chatwidget.rs` unless the change is
    trivial; prefer new modules/files and keep `chatwidget.rs` focused on orchestration.
- When running Rust commands (e.g. `just fix` or `just test`) be patient with the command and never try to kill them using the PID. Rust lock can make the execution slow, this is expected.
- For large GitHub Actions artifacts, prefer downloading the artifact ZIP directly with `gh api repos/<owner>/<repo>/actions/artifacts/<artifact_id>/zip > artifact.zip`. `gh run download` can stay quiet for 20+ minutes while still making progress, so do not assume it is stuck or kill it solely because there is no terminal output.
- When monitoring long-running manual CI workflows or artifact transfers, use long poll intervals. A process poll returns immediately when the process exits, so avoid midpoint checks that do not affect the outcome.
- In shell cleanup, use anchored, validated destructive commands instead of glob expansion.
- In zsh, avoid bare glob expansion in destructive commands.

Unless the user or environment specifically prohibits formatting, run `just fmt` (in the `codex-rs` directory) automatically after you have finished making code changes anywhere in this repository; do not ask for approval to run it.

Do not compile or run tests locally by default. Local compilation and test execution require an explicit user request. A request to implement, fix, validate, verify, finish, or check a change does not by itself authorize local compilation or tests. When the user explicitly requests local tests, follow these test rules:

1. Do not run `cargo test` directly. Use `just test` so test execution follows the repo defaults.
2. Run the test for the specific project that was changed. For example, if changes were made in `codex-rs/tui`, run `just test -p codex-tui`.
3. Once those pass, if any changes were made in common, core, or protocol, run the complete test suite with `just test`. Avoid `--all-features` for routine local runs because it expands the build matrix and can significantly increase `target/` disk usage; use it only when you specifically need full feature coverage. project-specific or individual tests can be run without asking the user, but do ask the user before running the complete test suite.

Run `just fix -p <project>` (in `codex-rs` directory) before finalizing a large change only when the user explicitly authorizes local compilation. Prefer scoping with `-p` to avoid slow workspace‑wide Clippy builds; only run `just fix` without `-p` if you changed shared crates. Do not re-run tests after running `fix` or `fmt`.

### Local test isolation

- Start local tests and their helpers with an allowlisted environment, a private temporary `HOME`, and fixture-owned Codex state. Clear inherited auth selectors such as `CODEX_AUTH_FILE`, provider credentials, and agent sockets before applying explicit fixture overrides. Use synthetic credentials for profile, login, and logout tests.
- Keep the operator's credential files and keyring outside the test process tree's reach. On Linux, Secret Service can discover the desktop bus at `/run/user/$UID/bus` even with `DBUS_SESSION_BUS_ADDRESS` unset. Use an isolated runner with a private runtime directory and no host keyring access, including kernel keyrings. For tests that need a credential service or login callback, provide a test-owned service or isolated loopback port.
- Before the suite starts, verify from inside the runner that host credential files are inaccessible and the host credential service cannot be contacted. If a desktop unlock prompt appears or real auth material reaches a test log, stop the run, notify the user, and keep the affected output out of CI artifacts and chat.

### CI installation and local artifact retention

- Keep only the current debug and current release runtime packages, including their required helper binaries and resources. Do not retain previous packages for rollback; rebuild the desired Git revision in CI when needed.
- Install a qualified CI build by atomically replacing the debug target. After user testing, promote that same verified build to release when requested; CI success alone does not authorize promotion.
- Treat downloaded ZIPs, tarballs, extracted duplicates, `.manual-build-*` directories and other installation staging as temporary. Remove them after successful installation or promotion; retain only what an unfinished operation still needs.
- Installing or promoting a build includes pruning superseded, unreferenced packages. Do not accumulate versioned `.ci-package-*` directories. Small source/run/checksum receipts may live outside download and staging directories.
- Before deleting artifacts, verify the exact paths, active debug/release selectors and live process references. Temporarily preserve an older package if a running process still needs its binaries or resources, then prune it after that process exits or is explicitly migrated. Do not restart user sessions merely to clean up.

### Default static preflight

Unless the user explicitly requests local compilation or tests, statically preflight the change and rely on remote CI for executable validation:

- Treat local compilation and tests as prohibited until the user explicitly requests them. Scope that authorization to what the user requested; do not treat one requested command as blanket permission for later compilation or tests.
- Do not infer authorization from a coding request, a request to verify the change, or the normal validation instructions above.
- Without explicit authorization, do not run `just fix`, `just test`, `cargo fix`, `cargo check`, `cargo clippy`, `cargo test`, `cargo build`, or any other command that compiles, links, or executes tests. This includes targeted crate tests and commands that compile as an implicit prerequisite.
- Compilation and test restrictions do not prohibit formatting. Continue to run `just fmt` unless formatting is separately prohibited.
- When formatting is prohibited, do not run `just fmt`, `cargo fmt`, or another formatter.
- Do not start a prohibited command with the intention of stopping it later. Use only read-only inspection, explicitly permitted formatting, and remote CI for the remaining validation.
- Inspect the complete final diff and `git status --short`.
- Compare edited Rust imports and wrapping against nearby rustfmt output. In particular, keep imports in the ordering used by the file; do not assume a newly inserted import is already in rustfmt order.
- Search changed Rust code for common workspace-denied Clippy patterns: unused imports, dead production methods added only for tests, `expect`/`unwrap` in production paths, redundant closures where a method reference works, and non-collapsed nested `if` statements.
- For `insta` snapshots, update and review the entire serialized snapshot rather than only visible text. Ratatui snapshots can include auxiliary metadata such as `Hidden by multi-width symbols` column positions, and spacing changes can alter that metadata without changing the apparent line contents.
- When a test calls a lower-level render/layout method directly, initialize state normally established by the outer render loop (for example clamped scroll offsets). Do not assert against sentinel/default state that production normalizes before rendering.
- In async integration tests, do not assume that completion of a parent turn means independently spawned child work has already reached a mock server. Poll captured requests with a bounded timeout using an existing test helper or the established `tokio::time::timeout` pattern.
- Before pushing follow-up fixes, statically re-check every failure reported by remote fmt, Clippy, and tests together; avoid fixing only the first diagnostic when the same log identifies related snapshot metadata or test-state mismatches.

### Static pre-commit checks learned from CI

Apply these checks to the final combined change before committing, including work integrated from other agents. Formatting and independent source review are not evidence that compilation or tests passed. Report the exact checks performed and leave executable validation to remote CI.

#### Rust change propagation

- For a changed struct, enum, or function signature, use workspace-wide searches to inventory constructors, exhaustive patterns, forwarding/reconstruction code, and callers. Include standalone binaries, samples, test modules, and platform-gated code, not just the owning crate. Added optional fields still require updating Rust literals; live and replay reconstruction must forward actual metadata rather than substitute `None`.
- Resolve imported types and methods against the actual crate facade, public re-exports, enabled features, and lockfile-pinned dependency source. Do not guess a path from a similarly named type or API in another version, and do not add a dependency merely to bypass an existing facade. Distinguish enum variants from associated compatibility constructors when matching errors.
- Check assertion trait bounds and borrow lifetimes before choosing a test idiom: whole-object `assert_eq!` needs `PartialEq`, `expect_err` needs `Debug` on the success type, and borrowed text must not outlive a temporary parsed body. Prefer a complete serialized comparison when that is the contract under test and the Rust type deliberately lacks equality.
- Import assertion and parameterization macros explicitly in new test files; do not rely on `super::*` to resolve macros unambiguously. Keep test-only imports in test modules and verify new sibling modules are registered. Use fallible test helpers with propagated errors where workspace lints disallow `expect` or `unwrap`.
- Inspect lexical guard scopes at every changed `.await`, including after explicit `drop` calls. Where a guard must end before awaiting, return owned data from a block and reacquire only at the intended boundary. Recheck existing lint expectations when changing borrowed guards to owned guards; do not mechanically suppress warnings or alter lock ownership just to satisfy a lint.

#### Fixtures and asynchronous contracts

- Compare fixtures with the current serialized contract, including `serde(skip)`, defaulted internal fields, raw CLI parsing versus resolved values, wire IDs versus typed IDs, and intermediate handshake RPCs. Update mock protocols and expected socket/profile identity together while retaining the original behavioral assertions.
- Gate race tests on the actual event or admission boundary being tested, not an earlier HTTP request or parent completion. A future polled once may remain queued on a FIFO mutex; continue polling it concurrently with work that must reacquire that mutex, or cancel it deliberately.
- Trace cancellation and completion ownership through success, explicit error, dropped caller, queued duplicate request, and actor exit. Channel closure may leave queued reply senders alive; termination is not proof of durable acknowledgement. A termination request or synthetic exit flag is not proof that a process and its output/event producers have stopped.
- Keep fast interruption, durable draining, and lazy initialization/prewarming distinct. If construction becomes lazy, audit every caller that previously relied on construction starting backend work. If cleanup stops sending a redundant RPC, finish test servers through an explicit test-owned signal after assertions rather than waiting for the obsolete RPC or increasing timeouts.
- Isolate configuration fixtures with owned temporary home and working directories and the existing managed-config overrides. Negative connection tests must assert the intended validation error or prove that no connection occurred; connection refusal from an already-stopped mock must not make them pass.

#### Workflows and generated artifacts

- Read changed workflows together with their composite actions, invoked recipes, and sourced scripts. Check job dependencies, skipped-job behavior, regeneration inputs, failure/cancellation upload conditions, working directories, and actual action/tool input names. Inspect supported CLI flags from available help or pinned documentation without invoking a build.
- For archived or sharded tests, trace each runtime helper from producer to upload to extraction to the exact path embedded in test binaries. Check executable permissions, profile/target directories, workspace remapping, remote-environment helpers, and environment variables that alter snapshots. A nextest archive alone may not contain every runtime dependency.
- Verify that sharding covers the intended test set and gates on both static checks and archive availability. Check cache restore/save paths and keys together; calculate dependency/toolchain hashes after any lockfile refresh, and retain useful artifacts when later checks fail without uploading stale files after failed generation.
- Audit changed manifests, workspace versions, Cargo dependency references, and paired Bazel lock updates together. For schemas, include standalone definitions, aggregate JSON, TypeScript imports/exports, and stable/experimental precomputed bundles. When generation requires compilation, use remote generation and inspect its full artifact diff; never claim that hand-edited source alone closes the generated-artifact gate.
- Read the complete failed CI log and account for every diagnostic across crates and targets before committing a repair. Compiler failures can hide later errors: proactively repeat the constructor/caller/import audit for the affected API. Fix confirmed errors first and inspect suspected cascading diagnostics rather than renaming genuinely used variables or weakening assertions.

## The `codex-core` crate

Over time, the `codex-core` crate (defined in `codex-rs/core/`) has become bloated because it is the largest crate, so it is often easier to add something new to `codex-core` rather than refactor out the library code you need so your new code neither takes a dependency on, nor contributes to the size of, `codex-core`.

To that end: **resist adding code to codex-core**!

Particularly when introducing a new concept/feature/API, before adding to `codex-core`, consider whether:

- There is an existing crate other than `codex-core` that is an appropriate place for your new code to live.
- It is time to introduce a new crate to the Cargo workspace for your new functionality. Refactor existing code as necessary to make this happen.

Likewise, when reviewing code, do not hesitate to push back on PRs that would unnecessarily add code to `codex-core`.

## Code Review Rules

### Crate API surface

Keep crate API surfaces as small as possible. Avoid proliferating test-only helpers.

### Breaking changes

Search for breaking changes in external integration surfaces:

- app-server APIs
- raw response item events (`rawResponseItem/*`), even while experimental
- CLI parameters
- configuration loading
- resuming sessions from existing rollouts

### Test authoring guidance

For agent changes prefer integration tests over unit tests. Integration tests are under `core/suite` and use `test_codex` to set up a test instance of codex.

Features that change the agent logic MUST add an integration test:

- Provide a list of major logic changes and user-facing behaviors that need to be tested.

If unit tests are needed, put them in a dedicated test file (\*\_tests.rs).
Avoid test-only functions in the main implementation.

Check whether there are existing helpers to make tests more streamlined and readable.

## TUI style conventions

See `codex-rs/tui/styles.md`.

## TUI code conventions

- Use concise styling helpers from ratatui’s Stylize trait.
  - Basic spans: use "text".into()
  - Styled spans: use "text".red(), "text".green(), "text".magenta(), "text".dim(), etc.
  - Prefer these over constructing styles with `Span::styled` and `Style` directly.
  - Example: patch summary file lines
    - Desired: vec!["  └ ".into(), "M".red(), " ".dim(), "tui/src/app.rs".dim()]

### TUI Styling (ratatui)

- Prefer Stylize helpers: use "text".dim(), .bold(), .cyan(), .italic(), .underlined() instead of manual Style where possible.
- Prefer simple conversions: use "text".into() for spans and vec![…].into() for lines; when inference is ambiguous (e.g., Paragraph::new/Cell::from), use Line::from(spans) or Span::from(text).
- Computed styles: if the Style is computed at runtime, using `Span::styled` is OK (`Span::from(text).set_style(style)` is also acceptable).
- Avoid hardcoded white: do not use `.white()`; prefer the default foreground (no color).
- Chaining: combine helpers by chaining for readability (e.g., url.cyan().underlined()).
- Single items: prefer "text".into(); use Line::from(text) or Span::from(text) only when the target type isn’t obvious from context, or when using .into() would require extra type annotations.
- Building lines: use vec![…].into() to construct a Line when the target type is obvious and no extra type annotations are needed; otherwise use Line::from(vec![…]).
- Avoid churn: don’t refactor between equivalent forms (Span::styled ↔ set_style, Line::from ↔ .into()) without a clear readability or functional gain; follow file‑local conventions and do not introduce type annotations solely to satisfy .into().
- Compactness: prefer the form that stays on one line after rustfmt; if only one of Line::from(vec![…]) or vec![…].into() avoids wrapping, choose that. If both wrap, pick the one with fewer wrapped lines.

### Text wrapping

- Always use textwrap::wrap to wrap plain strings.
- If you have a ratatui Line and you want to wrap it, use the helpers in tui/src/wrapping.rs, e.g. word_wrap_lines / word_wrap_line.
- If you need to indent wrapped lines, use the initial_indent / subsequent_indent options from RtOptions if you can, rather than writing custom logic.
- If you have a list of lines and you need to prefix them all with some prefix (optionally different on the first vs subsequent lines), use the `prefix_lines` helper from line_utils.

## Tests

### Test module organization

- When adding a new test module, define its contents in a separate sibling file rather than inline in the implementation file.
- Use an explicit `#[path = "..._tests.rs"]` attribute so the test filename is descriptive and easy to locate:

  ```rust
  #[cfg(test)]
  #[path = "parser_tests.rs"]
  mod tests;
  ```

- This applies only when introducing a new test module. Do not move or rewrite existing inline `#[cfg(test)] mod tests { ... }` modules solely to follow this convention.

### Snapshot tests

This repo uses snapshot tests (via `insta`), especially in `codex-rs/tui`, to validate rendered output.

**Requirement:** any change that affects user-visible UI (including adding new UI) must include
corresponding `insta` snapshot coverage (add a new snapshot test if one doesn't exist yet, or
update the existing snapshot). Review and accept snapshot updates as part of the PR so UI impact
is easy to review and future diffs stay visual.

When UI or text output changes intentionally, update the snapshots as follows:

- Run tests to generate any updated snapshots:
  - `just test -p codex-tui`
- Check what’s pending:
  - `cargo insta pending-snapshots -p codex-tui`
- Review changes by reading the generated `*.snap.new` files directly in the repo, or preview a specific file:
  - `cargo insta show -p codex-tui path/to/file.snap.new`
- Only if you intend to accept all new snapshots in this crate, run:
  - `cargo insta accept -p codex-tui`

If you don’t have the tool:

- `cargo install --locked cargo-insta`

### Benchmarks

cargo benchmarks can be run with `just bench`, use the divan crate to write new ones.

Use `just bench-smoke` to dry-run the benchmark for a single iteration to ensure it works.

### Test assertions

- Tests should use pretty_assertions::assert_eq for clearer diffs. Import this at the top of the test module if it isn't already.
- Prefer deep equals comparisons whenever possible. Perform `assert_eq!()` on entire objects, rather than individual fields.
- Avoid mutating process environment in tests; prefer passing environment-derived flags or dependencies from above.

### Spawning workspace binaries in tests (Cargo vs Bazel)

- Prefer `codex_utils_cargo_bin::cargo_bin("...")` over `assert_cmd::Command::cargo_bin(...)` or `escargot` when tests need to spawn first-party binaries.
  - Under Bazel, binaries and resources may live under runfiles; use `codex_utils_cargo_bin::cargo_bin` to resolve absolute paths that remain stable after `chdir`.
- When locating fixture files or test resources under Bazel, avoid `env!("CARGO_MANIFEST_DIR")`. Prefer `codex_utils_cargo_bin::find_resource!` so paths resolve correctly under both Cargo and Bazel runfiles.

### Integration tests

#### codex_core integration testing

- Prefer the utilities in `core_test_support::responses` when writing end-to-end Codex tests.
- Use `TestCodexBuilder::build_with_auto_env()` by default to ensure that new tests work with
  foreign app/exec OSes. See $remote-tests for details.
- All `mount_sse*` helpers return a `ResponseMock`; hold onto it so you can assert against outbound `/responses` POST bodies.
- Use `ResponseMock::single_request()` when a test should only issue one POST, or `ResponseMock::requests()` to inspect every captured `ResponsesRequest`.
- `ResponsesRequest` exposes helpers (`body_json`, `input`, `function_call_output`, `custom_tool_call_output`, `call_output`, `header`, `path`, `query_param`) so assertions can target structured payloads instead of manual JSON digging.
- Build SSE payloads with the provided `ev_*` constructors and the `sse(...)`.
- Prefer `wait_for_event` over `wait_for_event_with_timeout`.
- Prefer `mount_sse_once` over `mount_sse_once_match` or `mount_sse_sequence`

- Typical pattern:

  ```rust
  let mock = responses::mount_sse_once(&server, responses::sse(vec![
      responses::ev_response_created("resp-1"),
      responses::ev_function_call(call_id, "shell", &serde_json::to_string(&args)?),
      responses::ev_completed("resp-1"),
  ])).await;

  codex.submit(Op::UserTurn { ... }).await?;

  // Assert request body if needed.
  let request = mock.single_request();
  // assert using request.function_call_output(call_id) or request.json_body() or other helpers.
  ```

#### app-server integration testing

- Tests should exercise app-server's public JSON-RPC API.
- Use similar server mocking as for core integration tests.
- Use `TestAppServer::builder().build()` and `TestAppServer::send_thread_start_request_with_auto_env()`
  by default to ensure that new tests work with foreign app/exec OSes. See `$remote-tests` for
  details.

## App-server API Development Best Practices

These guidelines apply to app-server protocol work in `codex-rs`, especially:

- `app-server-protocol/src/protocol/common.rs`
- `app-server-protocol/src/protocol/v2.rs`

### Core Rules

- All active API development should happen in app-server v2. Do not add new API surface area to v1.
- Follow payload naming consistently:
  `*Params` for request payloads, `*Response` for responses, and `*Notification` for notifications.
- Expose RPC methods as `<resource>/<method>` and keep `<resource>` singular (for example, `thread/read`, `app/list`).
- Always expose fields as camelCase on the wire with `#[serde(rename_all = "camelCase")]` unless a tagged union or explicit compatibility requirement needs a targeted rename.
- Always expose string enum values as camelCase on the wire with matching serde and TS `rename_all = "camelCase"` annotations unless an explicit compatibility requirement needs targeted renames.
- Exception: config RPC payloads are expected to use snake_case to mirror config.toml keys (see the config read/write/list APIs in `app-server-protocol/src/protocol/v2.rs`).
- Always set `#[ts(export_to = "v2/")]` on v2 request/response/notification types so generated TypeScript lands in the correct namespace.
- Never use `#[serde(skip_serializing_if = "Option::is_none")]` for v2 API payload fields.
  Exception: client->server requests that intentionally have no params may use:
  `params: #[ts(type = "undefined")] #[serde(skip_serializing_if = "Option::is_none")] Option<()>`.
- Keep Rust and TS wire renames aligned. If a field or variant uses `#[serde(rename = "...")]`, add matching `#[ts(rename = "...")]`.
- For discriminated unions, use explicit tagging in both serializers:
  `#[serde(tag = "type", ...)]` and `#[ts(tag = "type", ...)]`.
- Prefer plain `String` IDs at the API boundary (do UUID parsing/conversion internally if needed).
- Timestamps should be integer Unix seconds (`i64`) and named `*_at` (for example, `created_at`, `updated_at`, `resets_at`).
- For experimental API surface area:
  use `#[experimental("method/or/field")]`, derive `ExperimentalApi` when field-level gating is needed, and use `inspect_params: true` in `common.rs` when only some fields of a method are experimental.

### Client->server request payloads (`*Params`)

- Every optional field must be annotated with `#[ts(optional = nullable)]`. Do not use `#[ts(optional = nullable)]` outside client->server request payloads (`*Params`).
- Optional collection fields (for example `Vec`, `HashMap`) must use `Option<...>` + `#[ts(optional = nullable)]`. Do not use `#[serde(default)]` to model optional collections, and do not use `skip_serializing_if` on v2 payload fields.
- When you want omission to mean `false` for boolean fields, use `#[serde(default, skip_serializing_if = "std::ops::Not::not")] pub field: bool` over `Option<bool>`.
- For new list methods, implement cursor pagination by default:
  request fields `pub cursor: Option<String>` and `pub limit: Option<u32>`,
  response fields `pub data: Vec<...>` and `pub next_cursor: Option<String>`.

### Development Workflow

- Update docs/examples when API behavior changes (at minimum `app-server/README.md`).
- Regenerate schema fixtures when API shapes change:
  `just write-app-server-schema`
  (and `just write-app-server-schema --experimental` when experimental API fixtures are affected).
- Validate with `just test -p codex-app-server-protocol`.
- Avoid boilerplate tests that only assert experimental field markers for individual
  request fields in `common.rs`; rely on schema generation/tests and behavioral coverage instead.

## Python Development Best Practices

### Ignore Python 2 compatibility

This project uses Python 3+. You should not use the `__future__` module.

If you need to worry about feature compatibility between different 3.xx point releases, check the
closest `pyproject.toml`'s `requires-python` field to see what minimum runtime version is supported.

## Platform Support

Tests and features must support Linux, macOS and Windows unless feature is explicitly OS-specific.

Codex supports running connected app-server and exec-server on different operating systems. See the
`$remote-tests` skill for details about integration testing these configurations.
