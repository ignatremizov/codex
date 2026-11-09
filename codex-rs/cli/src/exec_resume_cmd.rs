//! Route ordinary exec resume through shared admission without discarding native exec options.

use crate::schedule_cmd::Observation;
use crate::schedule_cmd::observe;
use crate::schedule_cmd::report;
use crate::schedule_cmd::validate_shared_input_options;
use codex_arg0::Arg0DispatchPaths;
use codex_exec::Cli as ExecCli;
use codex_exec::Command;
use codex_exec::resolve_last_resume_thread_id;
use codex_protocol::ThreadId;
use codex_tui::Cli as TuiCli;
use codex_tui::SessionArchiveCommandOptions;
use codex_tui::SessionScheduleClient;
use std::io::IsTerminal;

pub(crate) fn applies(cli: &ExecCli) -> bool {
    cli.remote.is_none()
        && cli.remote_auth_token_env.is_none()
        && !cli.cloud.enabled
        && cli.cloud.environment.is_none()
        && matches!(&cli.command, Some(Command::Resume(args)) if
            args.prompt.is_some() || cli.prompt.is_some() || !std::io::stdin().is_terminal())
}

#[derive(Debug, PartialEq, Eq)]
enum ResumeRoute {
    Shared,
    Native,
}

fn prepare_route(exec: &ExecCli, interactive: &mut TuiCli) -> anyhow::Result<ResumeRoute> {
    let Some(Command::Resume(args)) = &exec.command else {
        anyhow::bail!("shared exec routing requires resume");
    };
    if exec.trust {
        anyhow::bail!(
            "--trust is not supported by shared exec resume; configure project trust on the receiving server before submitting input"
        );
    }
    if interactive.approval_policy.is_some() || interactive.web_search {
        anyhow::bail!(
            "exec resume does not accept root --ask-for-approval or --search; for an unloaded thread use -c approval_policy=... or -c web_search=..."
        );
    }
    if exec.ephemeral || exec.thread_source.is_some() {
        anyhow::bail!("exec resume cannot change a saved thread's persistence or source");
    }

    *interactive.shared = (*exec.shared).clone();
    interactive.strict_config = exec.strict_config;
    interactive
        .config_overrides
        .raw_overrides
        .clone_from(&exec.config_overrides.raw_overrides);
    // Queue admission only transports text and cannot apply caller options.
    // Native resume applies them before admission and still requires the
    // canonical live-writer lease, so it cannot take over an already loaded owner.
    if validate_shared_input_options(interactive).is_err()
        || !args.images.is_empty()
        || exec.ignore_user_config
        || exec.ignore_rules
        || exec.output_schema.is_some()
        || exec.cyber_access_program.is_some()
    {
        Ok(ResumeRoute::Native)
    } else {
        Ok(ResumeRoute::Shared)
    }
}

pub(crate) async fn run(
    exec: ExecCli,
    mut interactive: TuiCli,
    arg0_paths: Arg0DispatchPaths,
) -> anyhow::Result<()> {
    if prepare_route(&exec, &mut interactive)? == ResumeRoute::Native {
        return Box::pin(codex_exec::run_local_resume_existing(exec, arg0_paths)).await;
    }
    let Some(Command::Resume(args)) = &exec.command else {
        anyhow::bail!("shared exec routing requires resume");
    };
    let prompt = codex_exec::resolve_prompt(args.prompt.clone().or_else(|| exec.prompt.clone()));
    if prompt.trim().is_empty() {
        anyhow::bail!("resume prompt must contain text");
    }
    let mut client = SessionScheduleClient::connect(SessionArchiveCommandOptions {
        cli: interactive,
        arg0_paths,
        explicit_remote_endpoint: None,
    })
    .await
    .map_err(report)?;
    let thread_id = if args.last {
        let lookup = client.last_resume_lookup().map_err(report)?;
        let id = resolve_last_resume_thread_id(
            &lookup.request_handle,
            lookup.request_id,
            lookup.model_provider_id,
            (!args.all).then_some(lookup.cwd),
            lookup.has_state_db,
        )
        .await?
        .ok_or_else(|| anyhow::anyhow!("No saved session found."))?;
        ThreadId::from_string(&id)?
    } else if let Some(target) = &args.session_id {
        client.resolve_thread(target).await.map_err(report)?
    } else {
        anyhow::bail!("resume requires a session UUID/name or --last");
    };
    let item = client
        .create(thread_id, prompt, chrono::Utc::now().timestamp())
        .await
        .map_err(report)?;
    eprintln!("Accepted input {} for thread {thread_id}.", item.id);
    let result = observe(&mut client, &item.id, Observation::Starter).await?;
    codex_exec::write_shared_turn_result(&result, exec.json, exec.last_message_file.as_deref())
}

#[cfg(test)]
#[path = "exec_resume_cmd_tests.rs"]
mod tests;
