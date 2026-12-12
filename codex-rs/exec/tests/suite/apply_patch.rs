#![allow(clippy::unwrap_used, unused_imports)]

use anyhow::Context;
use assert_cmd::prelude::*;
use codex_apply_patch::CODEX_CORE_APPLY_PATCH_ARG1;
use core_test_support::responses::ev_apply_patch_custom_tool_call;
use core_test_support::responses::ev_assistant_message;
use core_test_support::responses::ev_completed;
use core_test_support::responses::ev_exec_command_call_with_args;
use core_test_support::responses::mount_sse_sequence;
use core_test_support::responses::sse;
use core_test_support::responses::start_mock_server;
use pretty_assertions::assert_eq;
#[cfg(unix)]
use std::fmt::Write as _;
use std::fs;
#[cfg(unix)]
use std::path::Path;
use std::process::Command;
use tempfile::tempdir;

/// While we may add an `apply-patch` subcommand to the `codex` CLI multitool
/// at some point, we must ensure that the smaller `codex-exec` CLI can still
/// emulate the `apply_patch` CLI.
#[test]
fn test_standalone_exec_cli_can_use_apply_patch() -> anyhow::Result<()> {
    let tmp = tempdir()?;
    let absolute_path = tmp.path().join("source.txt");
    let patch = r#"*** Begin Patch
*** Update File: source.txt
@@
-original content
+modified by apply_patch
*** End Patch"#;
    let binary = codex_utils_cargo_bin::cargo_bin("codex-exec")?;
    let mut via_argument = assert_cmd::Command::new(&binary);
    via_argument.args([CODEX_CORE_APPLY_PATCH_ARG1, patch]);
    let mut via_stdin = assert_cmd::Command::new(binary);
    via_stdin
        .arg(CODEX_CORE_APPLY_PATCH_ARG1)
        .write_stdin(patch);
    for mut cmd in [via_argument, via_stdin] {
        fs::write(&absolute_path, "original content\n")?;
        cmd.current_dir(tmp.path())
            .assert()
            .success()
            .stdout("Success. Updated the following files:\nM source.txt\n")
            .stderr(predicates::str::is_empty());
        assert_eq!(
            fs::read_to_string(&absolute_path)?,
            "modified by apply_patch\n"
        );
    }
    Ok(())
}

#[cfg(not(target_os = "windows"))]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_apply_patch_tool() -> anyhow::Result<()> {
    use core_test_support::skip_if_no_network;
    use core_test_support::test_codex_exec::test_codex_exec;

    skip_if_no_network!(Ok(()));

    let test = test_codex_exec();
    let tmp_path = test.cwd_path().to_path_buf();
    let add_patch = r#"*** Begin Patch
*** Add File: test.md
+Hello world
*** End Patch"#;
    let update_patch = r#"*** Begin Patch
*** Update File: test.md
@@
-Hello world
+Final text
*** End Patch"#;
    let response_streams = vec![
        sse(vec![
            ev_apply_patch_custom_tool_call("request_0", add_patch),
            ev_completed("request_0"),
        ]),
        sse(vec![
            ev_apply_patch_custom_tool_call("request_1", update_patch),
            ev_completed("request_1"),
        ]),
        sse(vec![ev_completed("request_2")]),
    ];
    let server = start_mock_server().await;
    mount_sse_sequence(&server, response_streams).await;

    test.cmd_with_server(&server)
        .arg("--skip-git-repo-check")
        .arg("-s")
        .arg("danger-full-access")
        .arg("foo")
        .assert()
        .success();

    let final_path = tmp_path.join("test.md");
    let contents = std::fs::read_to_string(&final_path).expect("final file should be readable");
    assert_eq!(contents, "Final text\n");
    Ok(())
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn human_output_prints_unchanged_turn_diff_once() -> anyhow::Result<()> {
    use core_test_support::skip_if_no_network;
    use core_test_support::test_codex_exec::test_codex_exec;

    skip_if_no_network!(Ok(()));

    let test = test_codex_exec();
    let run_dir = test.cwd_path();
    Command::new("git")
        .args(["init", "--quiet"])
        .current_dir(run_dir)
        .assert()
        .success();
    fs::write(run_dir.join("probe.txt"), "value=1\n")?;
    Command::new("git")
        .args(["add", "probe.txt"])
        .current_dir(run_dir)
        .assert()
        .success();
    Command::new("git")
        .args([
            "-c",
            "user.name=Reproducer",
            "-c",
            "user.email=reproducer@example.invalid",
            "commit",
            "--quiet",
            "-m",
            "baseline",
        ])
        .current_dir(run_dir)
        .assert()
        .success();

    // Replay the reported single edit, unrelated command, and final response.
    let server = start_mock_server().await;
    let mock = mount_sse_sequence(
        &server,
        vec![
            sse(vec![
                ev_apply_patch_custom_tool_call(
                    "patch",
                    "*** Begin Patch\n*** Update File: probe.txt\n@@\n-value=1\n+value=2\n*** End Patch",
                ),
                ev_completed("response-1"),
            ]),
            sse(vec![
                ev_exec_command_call_with_args(
                    "command",
                    &serde_json::json!({
                        "cmd": "printf 'DIAG_CMD_OK\\n'",
                        "shell": "/bin/sh",
                        "login": false,
                        "yield_time_ms": 10_000,
                    }),
                ),
                ev_completed("response-2"),
            ]),
            sse(vec![
                ev_assistant_message("message", "DIAG_DONE"),
                ev_completed("response-3"),
            ]),
        ],
    )
    .await;
    let result = test
        .cmd_with_server(&server)
        .args([
            "--ephemeral",
            "--color",
            "never",
            "-s",
            "danger-full-access",
            "-c",
            "features.hooks=false",
            "-c",
            "features.shell_snapshot=false",
            "-c",
            "features.shell_snapshot_v2=false",
            "Replace value=1 with value=2 once, print DIAG_CMD_OK, then finish with DIAG_DONE.",
        ])
        .assert()
        .success()
        .stdout("DIAG_DONE\n");
    let stderr = String::from_utf8_lossy(&result.get_output().stderr);
    assert_eq!(fs::read_to_string(run_dir.join("probe.txt"))?, "value=2\n");
    assert_eq!(mock.requests().len(), 3);
    assert_eq!(stderr.matches("patch: completed").count(), 1, "{stderr}");
    assert_eq!(
        stderr.lines().filter(|line| *line == "DIAG_CMD_OK").count(),
        1,
        "{stderr}"
    );
    assert_eq!(
        stderr
            .lines()
            .filter(|line| *line == "diff --git a/probe.txt b/probe.txt")
            .count(),
        1,
        "{stderr}"
    );
    Ok(())
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn nested_apply_patch_alias_works_with_restricted_reads() -> anyhow::Result<()> {
    use core_test_support::skip_if_no_network;
    use core_test_support::skip_if_sandbox;
    use core_test_support::test_codex_exec::test_codex_exec;

    skip_if_no_network!(Ok(()));
    skip_if_sandbox!(Ok(()));
    #[cfg(target_os = "linux")]
    if super::sandbox::linux_sandbox_test_env().await.is_none() {
        return Ok(());
    }

    // InstallContext follows the real Codex binary. Place it at the package
    // entrypoint and stage the same launcher that ships in a normal package.
    let package = tempdir()?;
    let package_dir = package.path().canonicalize()?;
    let bin_dir = package_dir.join("bin");
    let path_dir = package_dir.join("codex-path");
    let resources_dir = package_dir.join("codex-resources");
    for dir in [&bin_dir, &path_dir, &resources_dir] {
        fs::create_dir(dir)?;
    }
    let source_codex = codex_utils_cargo_bin::cargo_bin("codex")?.canonicalize()?;
    let codex = bin_dir.join("codex");
    let apply_patch = path_dir.join("apply_patch");
    if fs::hard_link(&source_codex, &codex).is_err() {
        codex_utils_cargo_bin::copy_executable(&source_codex, &codex)?;
    }
    codex_utils_cargo_bin::write_executable(
        &apply_patch,
        include_str!("../../../../scripts/codex_package/apply_patch"),
    )?;
    #[cfg(target_os = "linux")]
    if let Some(bwrap) = codex_utils_cargo_bin::cargo_bin("bwrap").ok().or_else(|| {
        let bwrap = source_codex.parent()?.join("codex-resources/bwrap");
        bwrap.is_file().then_some(bwrap)
    }) {
        codex_utils_cargo_bin::copy_executable(&bwrap, &resources_dir.join("bwrap"))?;
    }
    fs::write(
        package_dir.join("codex-package.json"),
        serde_json::to_vec(&serde_json::json!({
            "layoutVersion": 1,
            "version": env!("CARGO_PKG_VERSION"),
            "entrypoint": "bin/codex",
            "resourcesDir": "codex-resources",
            "pathDir": "codex-path",
        }))?,
    )?;

    let test = test_codex_exec();
    let mut cmd = assert_cmd::Command::new(codex);
    cmd.arg("exec");
    run_nested_apply_patch(&test, cmd, &[&bin_dir, &path_dir], Some(&apply_patch)).await
}

#[cfg(target_os = "macos")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn nested_unbundled_apply_patch_alias_works_with_restricted_reads() -> anyhow::Result<()> {
    use core_test_support::skip_if_no_network;
    use core_test_support::skip_if_sandbox;
    use core_test_support::test_codex_exec::test_codex_exec;

    skip_if_no_network!(Ok(()));
    skip_if_sandbox!(Ok(()));
    let test = test_codex_exec();
    let binary = codex_utils_cargo_bin::cargo_bin("codex-exec")?.canonicalize()?;
    let binary_dir = binary.parent().context("codex-exec binary directory")?;
    run_nested_apply_patch(
        &test,
        test.cmd(),
        &[binary_dir],
        /*packaged_apply_patch*/ None,
    )
    .await
}

#[cfg(unix)]
async fn run_nested_apply_patch(
    test: &core_test_support::test_codex_exec::TestCodexExecBuilder,
    mut cmd: assert_cmd::Command,
    readable_dirs: &[&Path],
    packaged_apply_patch: Option<&Path>,
) -> anyhow::Result<()> {
    let mut readable_dirs_toml = String::new();
    for dir in readable_dirs {
        let dir = serde_json::to_string(dir)?;
        writeln!(readable_dirs_toml, "{dir} = \"read\"")?;
    }
    let home = test.home_path().canonicalize()?;
    let codex_home = serde_json::to_string(&home)?;
    fs::write(
        test.home_path().join("config.toml"),
        format!(
            r#"default_permissions = "aliases"
approval_policy = "never"
[features]
shell_snapshot = false
shell_snapshot_v2 = false
[permissions.aliases.filesystem]
":minimal" = "read"
":project_roots" = "write"
{readable_dirs_toml}{codex_home} = "none"
"#
        ),
    )?;
    fs::write(
        test.home_path().join("outside-workspace.txt"),
        "must remain unreadable to the script",
    )?;
    fs::write(
        test.cwd_path().join("patch.sh"),
        r#"set -e
test -x /bin/cat
if /bin/cat "$HOME/outside-workspace.txt" >/dev/null 2>&1; then exit 99; fi
resolved=$(command -v apply_patch) || { printf 'apply_patch was not found on PATH\n' >&2; exit 98; }
expected=${TEST_EXPECTED_APPLY_PATCH:?Expected fixture path is unavailable}
if [ "$expected" = unbundled ]; then
    case "$resolved" in
        "$HOME"/tmp/arg0-*/codex-arg0*/apply_patch) ;;
        *) printf 'Expected session apply_patch alias, resolved %s\n' "$resolved" >&2; exit 98 ;;
    esac
elif [ "$resolved" != "$expected" ]; then
    printf 'Expected packaged apply_patch, resolved %s\n' "$resolved" >&2
    exit 98
fi
apply_patch <<'PATCH'
*** Begin Patch
*** Add File: patched.txt
+through the nested alias
*** End Patch
PATCH
"#,
    )?;
    let server = start_mock_server().await;
    let mock = mount_sse_sequence(
        &server,
        vec![
            sse(vec![
                ev_exec_command_call_with_args(
                    "nested-patch",
                    &serde_json::json!({
                        "cmd": "/bin/sh patch.sh",
                        "shell": "/bin/sh",
                        "login": false,
                        "yield_time_ms": 10_000,
                    }),
                ),
                ev_completed("response-1"),
            ]),
            sse(vec![ev_completed("response-2")]),
        ],
    )
    .await;
    let expected_apply_patch = packaged_apply_patch.unwrap_or_else(|| Path::new("unbundled"));
    let run = cmd
        .current_dir(test.cwd_path())
        .env("TOKIO_WORKER_THREADS", "2")
        .env("HOME", &home)
        .env("CODEX_HOME", &home)
        .env("CODEX_SQLITE_HOME", &home)
        .env("TEST_EXPECTED_APPLY_PATCH", expected_apply_patch)
        .env_remove("CODEX_AUTH_FILE")
        .env_remove("CODEX_API_KEY")
        .env_remove("OPENAI_API_KEY")
        .arg("--skip-git-repo-check")
        .arg("-c")
        .arg("default_permissions=\"aliases\"")
        .arg("-c")
        .arg("approvals_reviewer=\"user\"")
        .arg("-c")
        .arg("model_provider=\"test\"")
        .arg("-c")
        .arg(format!(
            "model_providers.test={{name=\"test\",base_url={:?},wire_api=\"responses\",requires_openai_auth=false,supports_websockets=false}}",
            format!("{}/v1", server.uri())
        ))
        .arg("run the patch script")
        .assert()
        .success();
    let output = mock
        .function_call_output_text("nested-patch")
        .expect("tool output");
    assert!(
        output.contains("Process exited with code 0"),
        "{output}\n{}",
        String::from_utf8_lossy(&run.get_output().stderr)
    );
    assert_eq!(
        fs::read_to_string(test.cwd_path().join("patched.txt"))?,
        "through the nested alias\n"
    );
    Ok(())
}

#[cfg(not(target_os = "windows"))]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_apply_patch_freeform_tool() -> anyhow::Result<()> {
    use core_test_support::skip_if_no_network;
    use core_test_support::test_codex_exec::test_codex_exec;

    skip_if_no_network!(Ok(()));

    let test = test_codex_exec();
    let freeform_add_patch = r#"*** Begin Patch
*** Add File: app.py
+class BaseClass:
+  def method():
+    return False
*** End Patch"#;
    let freeform_update_patch = r#"*** Begin Patch
*** Update File: app.py
@@  def method():
-    return False
+
+    return True
*** End Patch"#;
    let response_streams = vec![
        sse(vec![
            ev_apply_patch_custom_tool_call("request_0", freeform_add_patch),
            ev_completed("request_0"),
        ]),
        sse(vec![
            ev_apply_patch_custom_tool_call("request_1", freeform_update_patch),
            ev_completed("request_1"),
        ]),
        sse(vec![ev_completed("request_2")]),
    ];
    let server = start_mock_server().await;
    mount_sse_sequence(&server, response_streams).await;

    test.cmd_with_server(&server)
        .arg("--skip-git-repo-check")
        .arg("-s")
        .arg("danger-full-access")
        .arg("foo")
        .assert()
        .success();

    // Verify final file contents
    let final_path = test.cwd_path().join("app.py");
    let contents = std::fs::read_to_string(&final_path).expect("final file should be readable");
    assert_eq!(
        contents,
        include_str!("../fixtures/apply_patch_freeform_final.txt")
    );
    Ok(())
}

#[cfg(not(target_os = "windows"))]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn shutdown_flushes_completed_turn_and_file_diff() -> anyhow::Result<()> {
    use codex_login::AuthDotJson;
    use codex_login::AuthKeyringBackendKind;
    use codex_login::TokenData;
    use codex_login::save_auth;
    use codex_login::token_data::IdTokenInfo;
    use codex_protocol::auth::AuthMode;
    use core_test_support::skip_if_no_network;
    use core_test_support::test_codex_exec::test_codex_exec;
    use std::sync::Arc;
    use std::sync::atomic::AtomicUsize;
    use std::sync::atomic::Ordering;
    use std::time::Duration;
    use wiremock::Mock;
    use wiremock::ResponseTemplate;
    use wiremock::matchers::method;

    skip_if_no_network!(Ok(()));

    let test = test_codex_exec();
    let run_dir = test.cwd_path();
    assert!(
        std::process::Command::new("git")
            .args(["init", "--quiet"])
            .current_dir(run_dir)
            .status()
            .context("initialize test git repository")?
            .success()
    );
    assert!(
        std::process::Command::new("git")
            .args([
                "remote",
                "add",
                "origin",
                "https://github.com/test-org/turn-profile-test.git",
            ])
            .current_dir(run_dir)
            .status()
            .context("add test git remote")?
            .success()
    );
    save_auth(
        test.home_path(),
        &AuthDotJson {
            auth_mode: Some(AuthMode::Chatgpt),
            openai_api_key: None,
            tokens: Some(TokenData {
                id_token: IdTokenInfo {
                    raw_jwt: "header.eyJhbGciOiJub25lIn0.eyJzdWIiOiJ1c2VyLTEyMyJ9.".to_string(),
                    ..Default::default()
                },
                access_token: "test-access-token".to_string(),
                refresh_token: "test-refresh-token".to_string(),
                oauth_provenance: None,
                login_owner_id: None,
                account_id: None,
            }),
            last_refresh: None,
            agent_identity: None,
            personal_access_token: None,
            bedrock_api_key: None,
            bedrock_access_keys: None,
        },
        codex_login::AuthCredentialsStoreMode::File,
        AuthKeyringBackendKind::default(),
    )?;

    let server = start_mock_server().await;
    let deliveries = Arc::new(AtomicUsize::new(0));
    let completed_deliveries = Arc::clone(&deliveries);
    Mock::given(method("POST"))
        .and(|request: &wiremock::Request| request.url.path().ends_with("events"))
        .respond_with(move |_request: &wiremock::Request| {
            // A request is counted only once its delayed handler has completed.
            std::thread::sleep(Duration::from_millis(750));
            completed_deliveries.fetch_add(1, Ordering::Release);
            ResponseTemplate::new(200)
        })
        .expect(3..)
        .mount(&server)
        .await;
    mount_sse_sequence(
        &server,
        vec![
            sse(vec![
                ev_apply_patch_custom_tool_call(
                    "request_0",
                    "*** Begin Patch\n*** Add File: flushed.md\n+persist this line\n*** End Patch",
                ),
                ev_completed("request_0"),
            ]),
            sse(vec![ev_completed("request_1")]),
        ],
    )
    .await;

    test.cmd_with_server(&server)
        .env_remove("CODEX_API_KEY")
        .env_remove("CODEX_ANALYTICS_EVENTS_CAPTURE_FILE")
        .arg("--skip-git-repo-check")
        .arg("-s")
        .arg("danger-full-access")
        .arg("-c")
        .arg("model_provider=\"test\"")
        .arg("-c")
        .arg(format!(
            "model_providers.test={{name=\"test\",base_url={:?},wire_api=\"responses\",requires_openai_auth=false,supports_websockets=false}}",
            format!("{}/v1", server.uri())
        ))
        .arg("-c")
        .arg("analytics.enabled=true")
        .arg("-c")
        .arg(format!("chatgpt_base_url={}", server.uri()))
        .arg("write the file")
        .assert()
        .success();

    let persisted = std::fs::read_to_string(run_dir.join("flushed.md"))
        .context("read file written by apply_patch")?;
    assert_eq!(persisted, "persist this line\n");

    let requests = server
        .received_requests()
        .await
        .context("read analytics requests")?;
    let request_paths = requests
        .iter()
        .map(|request| request.url.path().to_string())
        .collect::<Vec<_>>();
    let event_types = requests
        .iter()
        .filter(|request| request.url.path().ends_with("events"))
        .flat_map(|request| {
            serde_json::from_slice::<serde_json::Value>(&request.body)
                .ok()
                .and_then(|body| {
                    body.get("events")
                        .and_then(serde_json::Value::as_array)
                        .cloned()
                })
                .unwrap_or_default()
                .into_iter()
                .filter_map(|event| event["event_type"].as_str().map(str::to_owned))
                .collect::<Vec<_>>()
        })
        .collect::<Vec<_>>();
    assert!(
        deliveries.load(Ordering::Acquire) >= 3,
        "the runtime exited before the delayed analytics deliveries completed (completed={}, events={event_types:?}, paths={request_paths:?})",
        deliveries.load(Ordering::Acquire)
    );
    assert!(
        event_types.iter().any(|event| event == "codex_turn_event"),
        "no completed event was delivered; request paths: {request_paths:?}"
    );
    assert!(
        event_types
            .iter()
            .any(|event| event == "codex_accepted_line_fingerprints"),
        "no accepted-line event was delivered; request paths: {request_paths:?}"
    );

    Ok(())
}
