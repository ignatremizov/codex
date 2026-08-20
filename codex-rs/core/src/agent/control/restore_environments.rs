//! Preserve captured executors and bound restored selections to their current owner's authority.

use crate::config::Config;
use crate::config::PermissionProfileSnapshot;
use crate::environment_selection::EnvironmentConfigOrigin;
use crate::environment_selection::TurnEnvironmentSnapshot;
use crate::environment_selection::TurnEnvironmentState;
use crate::session::turn_context::TurnEnvironment;
use codex_protocol::error::CodexErr;
use codex_protocol::error::Result as CodexResult;
use codex_protocol::intersect_effective_permission_profiles;
use codex_protocol::models::PermissionProfile;
use codex_protocol::protocol::EnvironmentConfigState;
use codex_utils_path_uri::PathUri;
use futures::FutureExt;

pub(super) fn explicit_workspace_environments(
    config: &Config,
    parent: &TurnEnvironmentSnapshot,
) -> CodexResult<TurnEnvironmentSnapshot> {
    let cwd = PathUri::from_abs_path(&config.cwd);
    let workspace_roots = config
        .workspace_roots
        .iter()
        .map(PathUri::from_abs_path)
        .collect::<Vec<_>>();
    let mut captured = parent.clone();
    for environment in &mut captured.environments {
        let TurnEnvironmentState::Ready(environment) = environment else {
            return Err(CodexErr::InvalidRequest(
                "cannot override restoration workspaces while an owner environment is unavailable"
                    .to_string(),
            ));
        };
        if environment.environment().is_remote() {
            if environment.selection.cwd != cwd
                || environment.selection.workspace_roots != workspace_roots
            {
                return Err(CodexErr::InvalidRequest(
                    "host workspace overrides cannot be applied to a different remote executor workspace".to_string(),
                ));
            }
            continue;
        }
        // This is an explicit current-host boundary. Retain the exact captured executor
        // handle while normal startup derives its new configuration from the supplied Config.
        environment.selection.cwd = cwd.clone();
        environment.selection.workspace_roots = workspace_roots.clone();
        environment.config_origin = EnvironmentConfigOrigin::Thread;
        environment.shell_snapshot = futures::future::ready(None).boxed().shared();
        environment.shell_snapshot_cache = Default::default();
    }
    Ok(captured)
}

/// Bound cached child selections to the current owner's executor and authority.
/// Remote profiles require a symbolic proof; local profiles use materialized intersections.
pub(super) fn bound_cached_environment_selections(
    selections: &mut [codex_protocol::protocol::TurnEnvironmentSelection],
    cached_child: &TurnEnvironmentSnapshot,
    parent_environments: &TurnEnvironmentSnapshot,
    configured_owner: Option<&TurnEnvironmentSnapshot>,
    requested_thread_profile: Option<&PermissionProfileSnapshot>,
    thread_id: codex_protocol::ThreadId,
) -> CodexResult<()> {
    for selection in selections {
        let environment_id = &selection.environment_id;
        let invalid_environment = |reason: &str| {
            CodexErr::InvalidRequest(format!(
                "cannot resume multi-agent v2 child {thread_id}: cached environment {environment_id} {reason}"
            ))
        };
        // A retained pending attachment has no execution authority yet. It may keep
        // waiting on its captured owner's configuration while the same selection is
        // still pending; never replace that wait with thread defaults or ready config.
        if matches!(selection.config, EnvironmentConfigState::Pending) {
            let cached = cached_child
                .starting()
                .find(|cached| cached.selection == *selection)
                .ok_or_else(|| invalid_environment("has no retained pending child attachment"))?;
            let owner = parent_environments
                .starting()
                .find(|owner| owner.selection == *selection)
                .ok_or_else(|| {
                    invalid_environment("no longer matches a pending parent selection")
                })?;
            if !cached.shares_pending_binding_with(owner) {
                return Err(invalid_environment(
                    "no longer matches its pending parent executor",
                ));
            }
            // Model-driven spawn may inherit the configured attachment, whose completion
            // channel is distinct from the active turn.
            if cached.shares_pending_authority_with(owner)
                || configured_owner.is_some_and(|configured| {
                    configured
                        .starting()
                        .any(|configured| cached.shares_pending_authority_with(configured))
                })
            {
                continue;
            }
            return Err(invalid_environment(
                "has no matching pending owner configuration",
            ));
        }
        let owner_environment = parent_environments
            .turn_environments()
            .find(|environment| environment.selection.has_same_workspace(selection))
            .ok_or_else(|| invalid_environment("no longer matches a ready parent environment"))?;
        // A logical environment ID can be registered again with a different executor.
        // New owner settings cannot authorize work on the old cached handle.
        let cached = cached_child
            .turn_environments()
            .find(|environment| {
                environment.selection.has_same_workspace(selection)
                    && std::sync::Arc::ptr_eq(
                        environment.environment(),
                        owner_environment.environment(),
                    )
            })
            .ok_or_else(|| invalid_environment("has no matching cached child binding"))?;
        let owner_config = owner_environment.config();
        let from_thread = matches!(selection.config, EnvironmentConfigState::FromThread);
        let child_config = match &selection.config {
            EnvironmentConfigState::FromThread
                if cached.config_origin == EnvironmentConfigOrigin::Thread =>
            {
                cached.config()
            }
            EnvironmentConfigState::FromThread => {
                return Err(invalid_environment(
                    "did not derive its cached config from the child",
                ));
            }
            EnvironmentConfigState::Ready(config) => config,
            EnvironmentConfigState::Pending | EnvironmentConfigState::Failed(_) => {
                return Err(invalid_environment("configuration is not ready"));
            }
        };
        let mut bounded_config = child_config.clone();
        bounded_config.permission_profile = owner_config.permission_profile.clone();
        if bounded_config != *owner_config {
            return Err(invalid_environment(
                "configuration differs from the current parent",
            ));
        }
        let mut requested = child_config.permission_profile.clone();
        if from_thread && let Some(profile) = requested_thread_profile {
            // Explicit reopen may narrow the child's default beyond what it retained
            // at eviction. Do not mask that change with an old owner-ready attachment.
            requested = bound_environment_profile(
                owner_environment,
                &requested,
                profile,
                &invalid_environment,
            )?;
        }
        bounded_config.permission_profile = bound_environment_profile(
            owner_environment,
            &owner_config.permission_profile,
            &requested,
            &invalid_environment,
        )?;
        selection.config = EnvironmentConfigState::Ready(bounded_config);
    }
    Ok(())
}

fn bound_environment_profile(
    environment: &TurnEnvironment,
    authority: &PermissionProfileSnapshot,
    requested: &PermissionProfileSnapshot,
    invalid_environment: &impl Fn(&str) -> CodexErr,
) -> CodexResult<PermissionProfileSnapshot> {
    if authority == requested {
        return Ok(requested.clone());
    }
    if environment.environment().is_remote() {
        let authority = authority.permission_profile();
        let child_permissions = requested.permission_profile();
        let child_is_read_only =
            child_permissions.intersect_with_read_only().as_ref() == Some(child_permissions);
        let owner_read_only = authority.intersect_with_read_only();
        if matches!(authority, PermissionProfile::Managed { .. })
            && child_is_read_only
            && owner_read_only.as_ref().is_some_and(|read_only| {
                read_only == child_permissions
                    || read_only
                        .file_system_sandbox_policy()
                        .has_full_disk_read_access_for_convention(
                            environment.selection.cwd.infer_path_convention(),
                        )
            })
        {
            return Ok(requested.clone());
        }
        return Err(invalid_environment(
            "permissions changed on a remote executor",
        ));
    }
    let cwd = environment
        .selection
        .cwd
        .to_abs_path()
        .map_err(|_| invalid_environment("working directory is not a local absolute path"))?;
    let roots = environment
        .workspace_roots()
        .iter()
        .map(PathUri::to_abs_path)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|_| invalid_environment("workspace roots are not local absolute paths"))?;
    let authority = authority
        .permission_profile()
        .clone()
        .materialize_project_roots_with_workspace_roots(&roots);
    let requested = requested
        .permission_profile()
        .clone()
        .materialize_project_roots_with_workspace_roots(&roots);
    let permissions = intersect_effective_permission_profiles(&authority, &requested, &cwd)
        .map_err(|err| {
            invalid_environment(&format!("permissions cannot be intersected safely: {err}"))
        })?;
    Ok(PermissionProfileSnapshot::legacy(permissions))
}

#[cfg(test)]
#[path = "restore_environments_tests.rs"]
mod tests;
