use super::QueueResponse;
use super::THREAD_ID;
use super::respond_to_queue_request;
#[cfg(unix)]
use super::socket_test_home;
use anyhow::Context;
use anyhow::Result;
#[cfg(unix)]
use codex_login::AuthCredentialsStoreMode;
#[cfg(unix)]
use codex_login::AuthFileSelection;
use pretty_assertions::assert_eq;
#[cfg(unix)]
use std::path::Path;
use std::time::Duration;
use tempfile::TempDir;
use tokio::net::TcpListener;
use tokio::process::Command;
use tokio::time::timeout;

#[tokio::test]
async fn exec_resume_rejects_a_cloud_environment_without_cloud() -> Result<()> {
    let home = TempDir::new()?;
    let output = timeout(
        Duration::from_secs(/*secs*/ 30),
        Command::new(codex_utils_cargo_bin::cargo_bin("codex")?)
            .env("CODEX_HOME", home.path())
            .env_remove("CODEX_AUTH_FILE")
            .current_dir(home.path())
            .kill_on_drop(true)
            .args(["--env", "saved", "exec", "resume", THREAD_ID, "hello"])
            .output(),
    )
    .await??;
    assert!(!output.status.success());
    assert!(String::from_utf8(output.stderr)?.contains("--env requires --cloud"));
    Ok(())
}

#[tokio::test]
async fn schedule_wait_observes_its_receiving_turn_and_writes_the_final() -> Result<()> {
    let home = TempDir::new()?;
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let endpoint = format!("ws://{}", listener.local_addr()?);
    let server_home = home.path().to_path_buf();
    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await?;
        respond_to_queue_request(
            stream,
            &server_home,
            QueueResponse::Schedule { select_last: false },
        )
        .await
    });
    let answer = home.path().join("answer.txt");
    let output = timeout(
        Duration::from_secs(/*secs*/ 30),
        Command::new(codex_utils_cargo_bin::cargo_bin("codex")?)
            .env("CODEX_HOME", home.path())
            .env_remove("CODEX_AUTH_FILE")
            .env("CODEX_SCHEDULE_REMOTE_TOKEN", "test-token")
            .current_dir(home.path())
            .kill_on_drop(true)
            .args([
                "schedule",
                "--remote",
                &endpoint,
                "--remote-auth-token-env",
                "CODEX_SCHEDULE_REMOTE_TOKEN",
                "--thread",
                THREAD_ID,
                "--at",
                "2026-11-09T17:30:00+02:00",
                "--message",
                "scheduled prompt",
                "--wait",
                "-o",
            ])
            .arg(&answer)
            .output(),
    )
    .await
    .context("schedule command timed out")??;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let request = timeout(Duration::from_secs(/*secs*/ 10), server).await???;
    assert_eq!(
        (
            request["params"]["threadId"].as_str(),
            request["params"]["input"][0]["text"].as_str(),
            std::fs::read_to_string(answer)?
        ),
        (
            Some(THREAD_ID),
            Some("scheduled prompt"),
            "exact receiving turn answer".into()
        )
    );
    assert!(String::from_utf8(output.stdout)?.ends_with("exact receiving turn answer\n"));
    Ok(())
}

#[cfg(unix)]
async fn run_shared_exec_resume(
    home: &Path,
    cwd: &Path,
    args: &[&str],
    select_last: bool,
) -> Result<(std::process::Output, serde_json::Value)> {
    let profile =
        AuthFileSelection::Default.profile_identity(home, AuthCredentialsStoreMode::default());
    let socket =
        codex_app_server::app_server_profile_socket_path(home, &profile.profile_opaque_id)?;
    std::fs::create_dir_all(socket.as_path().parent().context("socket parent")?)?;
    let listener = tokio::net::UnixListener::bind(socket.as_path())?;
    let server_home = home.to_path_buf();
    let server = tokio::spawn(async move {
        let (probe, _) = listener.accept().await?;
        drop(probe);
        let (stream, _) = listener.accept().await?;
        respond_to_queue_request(
            stream,
            &server_home,
            QueueResponse::Schedule { select_last },
        )
        .await
    });
    let output = timeout(
        Duration::from_secs(/*secs*/ 30),
        Command::new(codex_utils_cargo_bin::cargo_bin("codex")?)
            .env("CODEX_HOME", home)
            .env_remove("CODEX_AUTH_FILE")
            .current_dir(cwd)
            .kill_on_drop(true)
            .args(["exec", "--json"])
            .args(args)
            .output(),
    )
    .await
    .context("shared exec command timed out")??;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let request = timeout(Duration::from_secs(/*secs*/ 10), server).await???;
    Ok((output, request))
}

#[cfg(unix)]
#[tokio::test]
async fn exec_resume_reuses_the_profile_daemon_and_emits_standard_final_json() -> Result<()> {
    let home = socket_test_home()?;
    let (output, request) = run_shared_exec_resume(
        home.path(),
        home.path(),
        &["resume", THREAD_ID, "resume prompt"],
        /*select_last*/ false,
    )
    .await?;
    assert_eq!(request["params"]["input"][0]["text"], "resume prompt");
    let events = String::from_utf8(output.stdout)?
        .lines()
        .map(serde_json::from_str::<serde_json::Value>)
        .collect::<serde_json::Result<Vec<_>>>()?;
    assert_eq!(
        events,
        vec![
            serde_json::json!({"type": "thread.started", "thread_id": THREAD_ID}),
            serde_json::json!({"type": "turn.started"}),
            serde_json::json!({
                "type": "item.completed",
                "item": {
                    "id": "actual-final",
                    "type": "agent_message",
                    "text": "exact receiving turn answer",
                    "phase": "final_answer",
                },
            }),
            serde_json::json!({
                "type": "turn.completed",
                "usage": {
                    "input_tokens": 0,
                    "cached_input_tokens": 0,
                    "cache_write_input_tokens": 0,
                    "output_tokens": 0,
                    "reasoning_output_tokens": 0,
                },
            }),
        ]
    );
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn shared_exec_last_picks_the_latest_updated_thread_in_the_requested_project() -> Result<()> {
    let home = socket_test_home()?;
    let workspace = home.path().join("project");
    std::fs::create_dir(&workspace)?;
    std::fs::write(
        home.path().join("config.toml"),
        r#"
model_provider = "resume-test"

[model_providers.resume-test]
name = "Resume test"
base_url = "https://example.invalid/v1"
"#,
    )?;
    let (_, request) = run_shared_exec_resume(
        home.path(),
        &workspace,
        &["resume", "--last", "resume in this project"],
        /*select_last*/ true,
    )
    .await?;
    assert_eq!(
        (
            &request["params"]["threadId"],
            &request["params"]["input"][0]["text"],
        ),
        (
            &serde_json::json!(THREAD_ID),
            &serde_json::json!("resume in this project"),
        ),
    );
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn shared_exec_rejects_trust_before_contacting_the_receiving_daemon() -> Result<()> {
    let home = socket_test_home()?;
    let profile = AuthFileSelection::Default
        .profile_identity(home.path(), AuthCredentialsStoreMode::default());
    let socket =
        codex_app_server::app_server_profile_socket_path(home.path(), &profile.profile_opaque_id)?;
    std::fs::create_dir_all(socket.as_path().parent().context("socket parent")?)?;
    let listener = tokio::net::UnixListener::bind(socket.as_path())?;
    let output = timeout(
        Duration::from_secs(/*secs*/ 30),
        Command::new(codex_utils_cargo_bin::cargo_bin("codex")?)
            .env("CODEX_HOME", home.path())
            .env_remove("CODEX_AUTH_FILE")
            .current_dir(home.path())
            .kill_on_drop(true)
            .args([
                "exec",
                "--trust",
                "resume",
                THREAD_ID,
                "must not be admitted",
            ])
            .output(),
    )
    .await
    .context("shared exec trust validation timed out")??;
    assert!(!output.status.success());
    assert!(String::from_utf8(output.stderr)?.contains(
        "--trust is not supported by shared exec resume; configure project trust on the receiving server before submitting input"
    ));
    assert!(
        timeout(Duration::from_millis(/*millis*/ 30), listener.accept())
            .await
            .is_err()
    );
    Ok(())
}
