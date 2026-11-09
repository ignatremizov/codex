//! Execute a noninteractive turn on an existing app server, using its configuration and credentials.

use super::*;
use anyhow::Context;
use codex_app_server_client::RemoteAppServerClient;
use codex_app_server_client::RemoteAppServerConnectArgs;
use codex_app_server_client::RemoteAppServerEndpoint;
use codex_app_server_protocol::ServerAuthProfile;
use codex_login::AuthCredentialsStoreMode;
use codex_login::AuthFileSelection;

pub(super) async fn run(cli: Cli, mut endpoint: RemoteAppServerEndpoint) -> anyhow::Result<()> {
    anyhow::ensure!(
        !cli.trust
            && !cli.ignore_user_config
            && !cli.ignore_rules
            && !cli.strict_config
            && !cli.ephemeral
            && cli.thread_source.is_none()
            && cli.cyber_access_program.is_none()
            && cli.output_schema.is_none()
            && cli.images.is_empty()
            && !cli.oss
            && cli.oss_provider.is_none()
            && cli.config_profile_v2.is_none()
            && cli.sandbox_mode.is_none()
            && !cli.auto_review
            && !cli.dangerously_bypass_approvals_and_sandbox
            && !cli.bypass_hook_trust
            && cli.cwd.is_none()
            && !cli.worktree
            && cli.add_dir.is_empty(),
        "--remote supports prompt, resume by UUID, model, reasoning effort, and output options; configure other agent settings on the server"
    );
    let mut model = None;
    let mut effort = None;
    for (key, value) in cli
        .config_overrides
        .parse_overrides()
        .map_err(anyhow::Error::msg)?
    {
        match key.as_str() {
            "model" => {
                model = Some(
                    serde_json::from_value::<String>(serde_json::to_value(value)?)
                        .context("invalid model override: expected a string")?,
                );
            }
            "model_reasoning_effort" => {
                effort = Some(
                    serde_json::from_value::<codex_protocol::openai_models::ReasoningEffort>(
                        serde_json::to_value(value)?,
                    )
                    .context("invalid model_reasoning_effort override")?,
                );
            }
            _ => anyhow::bail!(
                "--remote does not support config override `{key}`; configure it on the server"
            ),
        }
    }
    // Match local exec precedence: --model wins over -c model=... .
    let model = cli.model.clone().or(model);
    let (session_id, prompt) = match cli.command {
        None => (None, resolve_root_prompt(cli.prompt)),
        Some(ExecCommand::Resume(args)) => {
            anyhow::ensure!(
                !args.last && !args.all && args.images.is_empty(),
                "remote resume requires a thread UUID"
            );
            let id = args
                .session_id
                .filter(|id| Uuid::parse_str(id).is_ok())
                .ok_or_else(|| anyhow::anyhow!("remote resume requires a thread UUID"))?;
            (Some(id), resolve_prompt(args.prompt.or(cli.prompt)))
        }
        _ => anyhow::bail!("--remote supports exec and exec resume"),
    };
    let bound_output = cli
        .last_message_file
        .as_deref()
        .map(codex_exec_server::BoundOutput::open)
        .transpose()?;
    let mut processor: Box<dyn EventProcessor> = if cli.json {
        Box::new(EventProcessorWithJsonOutput::new(cli.last_message_file))
    } else {
        let ansi = match cli.color {
            cli::Color::Always => true,
            cli::Color::Never => false,
            cli::Color::Auto => supports_color::on_cached(Stream::Stderr).is_some(),
        };
        Box::new(EventProcessorWithHumanOutput::create_with_ansi(
            ansi,
            /*config*/ None,
            cli.last_message_file,
        ))
    };
    // Keep the profile proof previously required by the shared resume path.
    let use_profile_socket = cli.remote.as_deref() == Some("unix://");
    #[cfg(windows)]
    let mut require_local_peer = false;
    let local_identity = match &mut endpoint {
        RemoteAppServerEndpoint::UnixSocket { socket_path }
            if session_id.is_some() || use_profile_socket =>
        {
            let codex_home = find_codex_home()?;
            let selection = AuthFileSelection::from_env(&codex_home)?;
            let config = ConfigBuilder::default()
                .codex_home(codex_home.to_path_buf())
                .auth_file_selection(selection)
                .loader_overrides(LoaderOverrides {
                    ignore_login_requirements: true,
                    ..Default::default()
                })
                .build()
                .await?;
            let store = config.cli_auth_credentials_store_mode;
            anyhow::ensure!(
                store != AuthCredentialsStoreMode::Ephemeral,
                "ephemeral credentials are process-local; use an embedded runtime instead of a local app-server connection"
            );
            let profile = config
                .auth_file_selection
                .profile_identity(&config.codex_home, store);
            let expected_socket = codex_app_server_client::app_server_profile_socket_path(
                &config.codex_home,
                &profile.profile_opaque_id,
            )?;
            if use_profile_socket {
                *socket_path = expected_socket.clone();
            }
            if *socket_path == expected_socket
                && let Some(verified) = codex_app_server_client::verified_local_daemon_socket(
                    expected_socket.as_path(),
                )?
            {
                *socket_path = verified;
                #[cfg(windows)]
                {
                    require_local_peer = true;
                }
            }
            Some((
                config.codex_home,
                ServerAuthProfile {
                    profile_opaque_id: profile.profile_opaque_id,
                    display_label: profile.display_label,
                },
            ))
        }
        RemoteAppServerEndpoint::WebSocket { .. } if session_id.is_some() => {
            anyhow::ensure!(
                std::env::var_os("CODEX_AUTH_FILE").is_none(),
                "CODEX_AUTH_FILE cannot select credentials on a remote app server; configure the auth file on the server and reconnect without the local selector"
            );
            None
        }
        RemoteAppServerEndpoint::UnixSocket { .. } | RemoteAppServerEndpoint::WebSocket { .. } => {
            None
        }
    };
    let connect_args = RemoteAppServerConnectArgs {
        required_human_approval: false,
        endpoint,
        client_name: "codex_exec".into(),
        client_version: env!("CARGO_PKG_VERSION").into(),
        experimental_api: true,
        mcp_server_openai_form_elicitation: false,
        opt_out_notification_methods: Vec::new(),
        channel_capacity: DEFAULT_IN_PROCESS_CHANNEL_CAPACITY,
    };
    #[cfg(windows)]
    let mut remote = if require_local_peer {
        RemoteAppServerClient::connect_local_daemon(connect_args).await?
    } else {
        RemoteAppServerClient::connect(connect_args).await?
    };
    #[cfg(not(windows))]
    let mut remote = RemoteAppServerClient::connect(connect_args).await?;
    if let Some((home, profile)) = local_identity {
        remote.verify_local_auth_profile(&home, &profile).await?;
    }
    let client = AppServerClient::Remote(remote);
    let mut ids = RequestIdSequencer::new();
    let (thread, policy, reviewer) = if let Some(thread_id) = session_id {
        let response = client
            .request_typed::<ThreadResumeResponse>(ClientRequest::ThreadResume {
                request_id: ids.next(),
                params: ThreadResumeParams {
                    thread_id,
                    exclude_turns: true,
                    ..Default::default()
                },
            })
            .await?;
        (
            response.thread,
            response.approval_policy,
            response.approvals_reviewer,
        )
    } else {
        let response = client
            .request_typed::<ThreadStartResponse>(ClientRequest::ThreadStart {
                request_id: ids.next(),
                params: ThreadStartParams {
                    model: model.clone(),
                    ..Default::default()
                },
            })
            .await?;
        (
            response.thread,
            response.approval_policy,
            response.approvals_reviewer,
        )
    };
    anyhow::ensure!(
        !matches!(
            thread.status,
            codex_app_server_protocol::ThreadStatus::Active { .. }
        ),
        "remote thread already has an active turn"
    );
    processor.print_thread_started(&thread.id);
    approval_warning::warn_if_human_approval(policy, reviewer);
    let (interrupt_tx, interrupt_rx) = mpsc::unbounded_channel();
    tokio::spawn(async move {
        if tokio::signal::ctrl_c().await.is_ok() {
            let _ = interrupt_tx.send(());
        }
    });
    let response: TurnStartResponse = client
        .request_typed(ClientRequest::TurnStart {
            request_id: ids.next(),
            params: TurnStartParams {
                thread_id: thread.id.clone(),
                turn_trigger: Some("exec".into()),
                input: vec![codex_app_server_protocol::UserInput::Text {
                    text: prompt,
                    text_elements: Vec::new(),
                }],
                // Like other app-server clients, explicit overrides apply to this
                // turn and subsequent turns. Omission preserves the thread settings.
                model,
                effort,
                ..Default::default()
            },
        })
        .await?;
    finish_turn(
        client,
        ids,
        ExecTurn {
            thread_id: thread.id,
            turn_id: response.turn.id,
            ephemeral: thread.ephemeral,
            history_mode: thread.history_mode,
        },
        processor,
        bound_output,
        interrupt_rx,
    )
    .await
}
