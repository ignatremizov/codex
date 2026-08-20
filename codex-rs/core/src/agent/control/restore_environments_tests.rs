use super::*;
use crate::config::PermissionProfileSnapshot;
use crate::session::turn_context::TurnEnvironment;
use codex_exec_server::Environment;
use codex_protocol::config_types::WindowsSandboxLevel;
use codex_protocol::models::PermissionProfile;
use codex_protocol::permissions::FileSystemAccessMode;
use codex_protocol::permissions::FileSystemSandboxEntry;
use codex_protocol::permissions::NetworkSandboxPolicy;
use codex_protocol::protocol::EnvironmentConfig;
use codex_protocol::protocol::EnvironmentConfigState;
use codex_protocol::protocol::TurnEnvironmentSelection;
use pretty_assertions::assert_eq;
use std::sync::Arc;

fn captured_environment(
    config: &Config,
    exec_server_url: Option<String>,
) -> TurnEnvironmentSnapshot {
    let environment =
        Arc::new(Environment::create_for_tests(exec_server_url).expect("environment"));
    let selection = TurnEnvironmentSelection {
        environment_id: "captured-not-default".to_string(),
        selected_capability_roots: Default::default(),
        cwd: PathUri::from_abs_path(&config.cwd),
        workspace_roots: config
            .workspace_roots
            .iter()
            .map(PathUri::from_abs_path)
            .collect(),
        config: EnvironmentConfigState::Ready(EnvironmentConfig {
            environment_hooks: Default::default(),
            allow_login_shell: true,
            workspace_roots: Vec::new(),
            windows_sandbox_level: WindowsSandboxLevel::Disabled,
            windows_sandbox_type: codex_protocol::sandbox::SandboxType::None,
            use_legacy_landlock: false,
            permission_profile: PermissionProfileSnapshot::legacy(PermissionProfile::read_only()),
            shell_environment_policy: Default::default(),
            exec_policy: None,
            plugins: Default::default(),
            mcp_policy: None,
            network_policy: None,
            selected_capability_roots: Vec::new(),
        }),
    };
    TurnEnvironmentSnapshot {
        environments: vec![TurnEnvironmentState::Ready(TurnEnvironment::new(
            selection,
            EnvironmentConfigOrigin::Owner,
            environment,
            /*shell*/ None,
        ))],
    }
}

#[tokio::test]
async fn explicit_local_workspaces_keep_captured_executor_and_use_supplied_configuration() {
    let mut config = crate::config::test_config().await;
    let parent = captured_environment(&config, /*exec_server_url*/ None);
    let old_selections = parent.to_selections();
    config.cwd = config.cwd.join("requested-cwd");
    config.workspace_roots = vec![config.cwd.join("requested-root")];
    let restored = explicit_workspace_environments(&config, &parent).expect("local override");
    assert_eq!(
        restored.to_selections(),
        vec![TurnEnvironmentSelection {
            environment_id: "captured-not-default".to_string(),
            selected_capability_roots: Default::default(),
            cwd: PathUri::from_abs_path(&config.cwd),
            workspace_roots: config
                .workspace_roots
                .iter()
                .map(PathUri::from_abs_path)
                .collect(),
            config: EnvironmentConfigState::FromThread,
        }]
    );
    assert!(Arc::ptr_eq(
        restored
            .resolve_env(Some("captured-not-default"))
            .expect("restored environment")
            .environment(),
        parent
            .resolve_env(Some("captured-not-default"))
            .expect("parent environment")
            .environment(),
    ));
    assert_eq!(parent.to_selections(), old_selections);
}

#[tokio::test]
async fn explicit_remote_workspaces_preserve_unchanged_selection_and_reject_host_rebasing() {
    let mut config = crate::config::test_config().await;
    let parent = captured_environment(&config, Some("ws://127.0.0.1:8765".to_string()));
    let original = parent.to_selections();
    let unchanged =
        explicit_workspace_environments(&config, &parent).expect("unchanged remote roots");
    assert_eq!(unchanged.to_selections(), original);
    assert!(Arc::ptr_eq(
        unchanged
            .resolve_env(Some("captured-not-default"))
            .expect("restored environment")
            .environment(),
        parent
            .resolve_env(Some("captured-not-default"))
            .expect("parent environment")
            .environment(),
    ));
    config.workspace_roots = vec![config.cwd.join("host-only-root")];
    assert!(explicit_workspace_environments(&config, &parent).is_err());
    assert_eq!(parent.to_selections(), original);
}

#[tokio::test]
async fn cached_remote_permissions_require_a_managed_read_only_reduction() {
    let config = crate::config::test_config().await;
    let limited = PermissionProfile::default();
    let mut limited_with_network = limited.clone();
    if let PermissionProfile::Managed { network, .. } = &mut limited_with_network {
        *network = NetworkSandboxPolicy::Enabled;
    }
    for (owner, child, accepted) in [
        (
            PermissionProfile::workspace_write(),
            PermissionProfile::read_only(),
            true,
        ),
        (PermissionProfile::workspace_write(), limited.clone(), true),
        (limited_with_network, limited.clone(), true),
        (limited, PermissionProfile::read_only(), false),
        (
            PermissionProfile::Disabled,
            PermissionProfile::read_only(),
            false,
        ),
        (
            PermissionProfile::External {
                network: NetworkSandboxPolicy::Restricted,
            },
            PermissionProfile::read_only(),
            false,
        ),
        (
            PermissionProfile::read_only(),
            PermissionProfile::workspace_write(),
            false,
        ),
        (
            PermissionProfile::read_only(),
            PermissionProfile::Disabled,
            false,
        ),
    ] {
        let mut parent = captured_environment(&config, Some("ws://127.0.0.1:8765".to_string()));
        let TurnEnvironmentState::Ready(environment) = &mut parent.environments[0] else {
            panic!("ready environment");
        };
        // A foreign executor path must never need materialization on the app-server host.
        environment.selection.cwd = PathUri::parse("file:///C:/remote/work").expect("remote cwd");
        environment.selection.workspace_roots = vec![environment.selection.cwd.clone()];
        let EnvironmentConfigState::Ready(owner_config) = &mut environment.selection.config else {
            panic!("ready owner config");
        };
        owner_config.permission_profile = PermissionProfileSnapshot::legacy(owner.clone());
        let mut selections = parent.to_selections();
        let EnvironmentConfigState::Ready(child_config) = &mut selections[0].config else {
            panic!("ready child config");
        };
        child_config.permission_profile = PermissionProfileSnapshot::legacy(child.clone());
        let original = selections.clone();
        let result = bound_cached_environment_selections(
            &mut selections,
            &parent,
            &parent,
            /*configured_owner*/ None,
            /*requested_thread_profile*/ None,
            codex_protocol::ThreadId::new(),
        );
        assert_eq!(result.is_ok(), accepted, "owner={owner:?}, child={child:?}");
        assert_eq!(selections, original);
    }
}

#[tokio::test]
async fn cached_remote_reduction_preserves_attachment_and_non_permission_checks() {
    let config = crate::config::test_config().await;
    let parent = captured_environment(&config, Some("ws://127.0.0.1:8765".to_string()));
    let original = parent.to_selections();
    let mut changed_identity = original.clone();
    changed_identity[0].environment_id = "other-executor".to_string();
    let mut changed_cwd = original.clone();
    changed_cwd[0].cwd = PathUri::parse("file:///C:/different/work").expect("remote cwd");
    let mut changed_roots = original.clone();
    changed_roots[0]
        .workspace_roots
        .push(PathUri::parse("file:///C:/extra/root").expect("extra root"));
    let mut changed_config = original.clone();
    let EnvironmentConfigState::Ready(config) = &mut changed_config[0].config else {
        panic!("ready config");
    };
    config.allow_login_shell = false;
    for mut selections in [changed_identity, changed_cwd, changed_roots, changed_config] {
        assert!(
            bound_cached_environment_selections(
                &mut selections,
                &parent,
                &parent,
                /*configured_owner*/ None,
                /*requested_thread_profile*/ None,
                codex_protocol::ThreadId::new(),
            )
            .is_err()
        );
    }
    let mut child = parent.clone();
    let TurnEnvironmentState::Ready(environment) = &mut child.environments[0] else {
        panic!("ready executor");
    };
    environment.config_origin = EnvironmentConfigOrigin::Thread;
    let mut from_thread = child.to_selections();
    assert_eq!(from_thread[0].config, EnvironmentConfigState::FromThread);
    bound_cached_environment_selections(
        &mut from_thread,
        &child,
        &parent,
        /*configured_owner*/ None,
        /*requested_thread_profile*/ None,
        codex_protocol::ThreadId::new(),
    )
    .expect("pin current owner authority");
    assert_eq!(from_thread, original);
    let mut from_thread = child.to_selections();
    bound_cached_environment_selections(
        &mut from_thread,
        &child,
        &child,
        /*configured_owner*/ None,
        /*requested_thread_profile*/ None,
        codex_protocol::ThreadId::new(),
    )
    .expect("restore an unchanged thread-owned attachment");
    assert_eq!(from_thread, original);
}

#[tokio::test]
async fn cached_remote_read_authority_uses_the_executor_path_convention() {
    use codex_protocol::permissions::FileSystemAccessMode;
    use codex_protocol::permissions::FileSystemPath;
    use codex_protocol::permissions::FileSystemSandboxEntry;
    use codex_protocol::permissions::FileSystemSandboxPolicy;
    use codex_protocol::permissions::FileSystemSpecialPath;

    let config = crate::config::test_config().await;
    let mut file_system = FileSystemSandboxPolicy::read_only();
    file_system.entries.push(FileSystemSandboxEntry {
        path: FileSystemPath::Special {
            value: FileSystemSpecialPath::SlashTmp,
        },
        access: FileSystemAccessMode::Deny,
        missing_path_behavior: None,
    });
    let owner =
        PermissionProfile::from_runtime_permissions(&file_system, NetworkSandboxPolicy::Restricted);
    for (cwd, accepted) in [
        ("file:///remote/work", false),
        ("file:///C:/remote/work", true),
    ] {
        let mut parent = captured_environment(&config, Some("ws://127.0.0.1:8765".to_string()));
        let TurnEnvironmentState::Ready(environment) = &mut parent.environments[0] else {
            panic!("ready owner executor");
        };
        environment.selection.cwd = PathUri::parse(cwd).expect("executor cwd");
        environment.selection.workspace_roots = vec![environment.selection.cwd.clone()];
        let EnvironmentConfigState::Ready(config) = &mut environment.selection.config else {
            panic!("ready owner configuration");
        };
        config.permission_profile = PermissionProfileSnapshot::legacy(owner.clone());
        let mut selections = parent.to_selections();
        let EnvironmentConfigState::Ready(config) = &mut selections[0].config else {
            panic!("ready child configuration");
        };
        config.permission_profile =
            PermissionProfileSnapshot::legacy(PermissionProfile::read_only());
        let original = selections.clone();
        assert_eq!(
            bound_cached_environment_selections(
                &mut selections,
                &parent,
                &parent,
                /*configured_owner*/ None,
                /*requested_thread_profile*/ None,
                codex_protocol::ThreadId::new(),
            )
            .is_ok(),
            accepted,
            "remote convention for {cwd}"
        );
        assert_eq!(selections, original);
    }
}

#[tokio::test]
async fn cached_local_permissions_are_intersected_with_owner_authority() {
    let config = crate::config::test_config().await;
    let parent = captured_environment(&config, /*exec_server_url*/ None);
    let original = parent.to_selections();
    let mut selections = original.clone();
    let EnvironmentConfigState::Ready(child_config) = &mut selections[0].config else {
        panic!("ready child config");
    };
    child_config.permission_profile =
        PermissionProfileSnapshot::legacy(PermissionProfile::Disabled);
    bound_cached_environment_selections(
        &mut selections,
        &parent,
        &parent,
        /*configured_owner*/ None,
        /*requested_thread_profile*/ None,
        codex_protocol::ThreadId::new(),
    )
    .expect("intersect local permissions");
    assert_eq!(selections, original);
}

#[tokio::test]
async fn cached_thread_owned_policy_cannot_replace_the_live_owner_ceiling() {
    let config = crate::config::test_config().await;
    let mut child = captured_environment(&config, /*exec_server_url*/ None);
    let mut owner = child.clone();
    let child_denied = config.cwd.join("child-private");
    let owner_denied = config.cwd.join("owner-private");
    for (snapshot, denied, network) in [
        (&mut child, &child_denied, NetworkSandboxPolicy::Enabled),
        (&mut owner, &owner_denied, NetworkSandboxPolicy::Restricted),
    ] {
        let TurnEnvironmentState::Ready(environment) = &mut snapshot.environments[0] else {
            panic!("ready executor");
        };
        environment.config_origin = EnvironmentConfigOrigin::Thread;
        let EnvironmentConfigState::Ready(config) = &mut environment.selection.config else {
            panic!("ready environment config");
        };
        let mut policy = PermissionProfile::read_only().file_system_sandbox_policy();
        policy.entries.push(FileSystemSandboxEntry::new(
            PathUri::from_abs_path(denied).into(),
            FileSystemAccessMode::Deny,
        ));
        config.permission_profile = PermissionProfileSnapshot::legacy(
            PermissionProfile::from_runtime_permissions(&policy, network),
        );
    }

    let new_executor = captured_environment(&config, /*exec_server_url*/ None);
    let concrete = child
        .turn_environments()
        .map(|environment| environment.selection.clone())
        .collect();
    for mut selections in [child.to_selections(), concrete] {
        let error = bound_cached_environment_selections(
            &mut selections,
            &child,
            &new_executor,
            /*configured_owner*/ None,
            /*requested_thread_profile*/ None,
            codex_protocol::ThreadId::new(),
        )
        .expect_err("the same workspace metadata cannot substitute a different executor");
        assert!(
            error
                .to_string()
                .contains("no matching cached child binding"),
            "unexpected restoration error: {error}",
        );
    }

    let reopened_denied = config.cwd.join("reopened-private");
    let mut reopened_policy = PermissionProfile::read_only().file_system_sandbox_policy();
    reopened_policy.entries.push(FileSystemSandboxEntry::new(
        PathUri::from_abs_path(&reopened_denied).into(),
        FileSystemAccessMode::Deny,
    ));
    let reopened = PermissionProfileSnapshot::legacy(PermissionProfile::from_runtime_permissions(
        &reopened_policy,
        NetworkSandboxPolicy::Restricted,
    ));
    let mut selections = child.to_selections();
    bound_cached_environment_selections(
        &mut selections,
        &child,
        &owner,
        /*configured_owner*/ None,
        Some(&reopened),
        codex_protocol::ThreadId::new(),
    )
    .expect("intersect the cached thread-owned policy with current owner authority");
    let EnvironmentConfigState::Ready(restored) = &selections[0].config else {
        panic!("restore with bounded permissions");
    };
    let permissions = restored.permission_profile.permission_profile();
    let policy = permissions.file_system_sandbox_policy();
    let cwd = config.cwd.as_path();
    assert_eq!(
        (
            policy.can_read_local_path_with_cwd(child_denied.as_path(), cwd),
            policy.can_read_local_path_with_cwd(owner_denied.as_path(), cwd),
            policy.can_read_local_path_with_cwd(reopened_denied.as_path(), cwd),
            policy.can_read_local_path_with_cwd(cwd, cwd),
            policy.can_write_local_path_with_cwd(cwd, cwd),
            permissions.network_sandbox_policy(),
        ),
        (
            false,
            false,
            false,
            true,
            false,
            NetworkSandboxPolicy::Restricted,
        ),
    );
}
