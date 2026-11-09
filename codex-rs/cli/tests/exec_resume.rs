use anyhow::Context;
use core_test_support::responses::start_sse_server;
use core_test_support::skip_if_no_network;
use pretty_assertions::assert_eq;
use std::time::Duration;
use tempfile::TempDir;
use tokio::process::Command;
use tokio::time::timeout;

#[tokio::test]
async fn local_exec_resume_with_overrides_does_not_create_a_missing_thread() -> anyhow::Result<()> {
    skip_if_no_network!(Ok(()));
    let server = start_sse_server().await;
    let base_url = serde_json::to_string(&format!("{}/v1", server.uri()))?;
    let provider = format!(
        r#"model_providers.resume_fixture={{name="Resume fixture",base_url={base_url},request_max_retries=0,stream_max_retries=0}}"#,
    );
    let codex = codex_utils_cargo_bin::cargo_bin("codex")?;
    for (selector, error) in [
        (
            "missing-thread-name",
            "No active session found matching 'missing-thread-name'.",
        ),
        ("--last", "No saved session found."),
    ] {
        let home = TempDir::new()?;
        let workspace = TempDir::new()?;
        let output = timeout(
            Duration::from_secs(/*secs*/ 30),
            Command::new(&codex)
                .current_dir(workspace.path())
                .env("CODEX_HOME", home.path())
                .env("CODEX_SQLITE_HOME", home.path())
                .env("TOKIO_WORKER_THREADS", "2")
                .env_remove("CODEX_AUTH_FILE")
                .kill_on_drop(true)
                .args([
                    "exec",
                    "--json",
                    "--skip-git-repo-check",
                    "-c",
                    r#"model_provider="resume_fixture""#,
                    "-c",
                    &provider,
                    "-c",
                    "features.plugins=false",
                    "resume",
                    selector,
                    "Continue what we were doing.",
                ])
                .output(),
        )
        .await
        .context("exec resume did not return promptly")??;
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(!output.status.success());
        assert!(stderr.contains(error), "{stderr}");
        assert_eq!(String::from_utf8(output.stdout)?, "");
        assert!(!home.path().join("sessions").exists());
    }

    let requests = server
        .received_requests()
        .await
        .context("recorded requests")?;
    assert!(
        !requests
            .iter()
            .any(|request| request.url.path().ends_with("/responses"))
    );
    Ok(())
}
