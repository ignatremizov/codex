use super::THREAD_TITLE_MAX_CHARS;
use super::THREAD_TITLE_PROMPT_MAX_BYTES;
use super::THREAD_TITLE_RECENT_MESSAGES;
use super::parse_thread_title;
use super::recent_conversation_messages;
use super::recent_conversation_thread_title_prompt;
use crate::app::session_lifecycle::ThreadAttachPresentation;
use crate::app::test_support::make_test_app;
use crate::app_command::AppCommand;
use crate::app_event::AppEvent;
use crate::app_event_sender::AppEventSender;
use crate::chatwidget::tests::helpers::normalize_snapshot_paths;
use crate::chatwidget::tests::helpers::render_bottom_popup;
use crate::temporary_structured_request::TemporaryThreadKind;
use crate::test_support::PathBufExt;
use codex_app_server_client::AppServerEvent;
use codex_app_server_protocol::ServerNotification;
use codex_app_server_protocol::ThreadItem;
use codex_app_server_protocol::ThreadItemPayload;
use codex_app_server_protocol::ThreadSource;
use codex_app_server_protocol::Turn;
use codex_app_server_protocol::TurnStatus;
use codex_app_server_protocol::UserInput;
use codex_model_provider_info::ModelProviderInfo;
use codex_protocol::ThreadId;
use codex_protocol::models::MessagePhase;
use core_test_support::responses;
use crossterm::event::KeyCode;
use crossterm::event::KeyEvent;
use crossterm::event::KeyModifiers;
use pretty_assertions::assert_eq;
use tempfile::tempdir;
use tokio::sync::mpsc::unbounded_channel;
use tokio_util::sync::CancellationToken;

const EXPECTED_THREAD_TITLE_INSTRUCTIONS: &str = concat!(
    "Generate a concise, single-line task title of at most 36 characters ",
    "and under five words where possible. Start with an imperative verb. ",
    "Capitalize only the first word unless the user's language, proper nouns, ",
    "acronyms, or code terms require otherwise. Preserve ticket references ",
    "exactly. Write in the user's language. Do not use quotes, markdown, ",
    "or trailing punctuation. Do not answer the request."
);
const KEBAB_CASE_INSTRUCTIONS: &str =
    "Generate a concise task name in lowercase kebab-case, such as fix-login-timeout.";

#[tokio::test]
async fn cloud_rename_does_not_start_a_hidden_title_turn() -> color_eyre::Result<()> {
    let mut app = make_test_app().await;
    let thread_id = ThreadId::new();
    let (client, mut commands, _server_events) =
        codex_app_server_client::CloudClient::channel(/*capacity*/ 1);
    let server = crate::app_server_session::AppServerSession::new(
        crate::backend_id::BackendId::new(),
        codex_app_server_client::AppServerClient::Cloud(client),
        crate::app_server_session::ThreadParamsMode::Cloud,
    );
    app.generate_thread_title(
        &server,
        thread_id,
        uuid::Uuid::new_v4(),
        recent_conversation_thread_title_prompt(
            "Fix the login timeout",
            EXPECTED_THREAD_TITLE_INSTRUCTIONS,
        ),
    );
    assert!(app.threads.pending_thread_titles.is_empty());
    assert!(commands.try_recv().is_err());
    Ok(())
}

#[tokio::test]
async fn slash_rename_generates_editable_title_through_embedded_app_server()
-> color_eyre::Result<()> {
    check_thread_title_generation(TitleScenario::Suggestion).await
}

#[tokio::test]
async fn slash_rename_uses_custom_naming_instructions() -> color_eyre::Result<()> {
    check_thread_title_generation(TitleScenario::CustomPrompt).await
}

#[tokio::test]
async fn slash_rename_uses_default_instructions_for_blank_prompt() -> color_eyre::Result<()> {
    check_thread_title_generation(TitleScenario::BlankPrompt).await
}

#[tokio::test]
async fn manual_rename_cancels_running_thread_title() -> color_eyre::Result<()> {
    check_thread_title_generation(TitleScenario::ManualRename).await
}

#[tokio::test]
async fn overview_rename_cancels_running_thread_title() -> color_eyre::Result<()> {
    check_thread_title_generation(TitleScenario::OverviewRename).await
}

#[derive(Clone, Copy)]
enum TitleScenario {
    Suggestion,
    CustomPrompt,
    BlankPrompt,
    ManualRename,
    OverviewRename,
}

async fn check_thread_title_generation(scenario: TitleScenario) -> color_eyre::Result<()> {
    let cancel = matches!(
        scenario,
        TitleScenario::ManualRename | TitleScenario::OverviewRename
    );
    let server = wiremock::MockServer::start().await;
    let user_message = "Fix the login timeout";
    let title = if matches!(scenario, TitleScenario::CustomPrompt) {
        "fix-login-timeout"
    } else {
        "Fix login timeout"
    };
    let mut template = responses::sse_response(responses::sse(vec![
        responses::ev_response_created("title-response"),
        responses::ev_assistant_message(
            "title-message",
            &serde_json::json!({ "title": title }).to_string(),
        ),
        responses::ev_completed("title-response"),
    ]));
    if cancel {
        template = template.set_delay(std::time::Duration::from_secs(/*secs*/ 60));
    }
    let response = responses::mount_response_once(&server, template).await;
    let codex_home = tempdir()?;
    let provider_id = "thread-title-test";
    std::fs::write(
        codex_home.path().join("config.toml"),
        format!(
            "model = \"gpt-5.2\"\n\
             model_provider = \"{provider_id}\"\n\n\
             [model_providers.{provider_id}]\n\
             name = \"Thread title test\"\n\
             base_url = \"{}/v1\"\n\
             wire_api = \"responses\"\n\
             request_max_retries = 0\n\
             stream_max_retries = 0\n",
            server.uri()
        ),
    )?;

    let mut app = make_test_app().await;
    app.local_settings.tui.rename_prompt = match scenario {
        TitleScenario::CustomPrompt => Some(format!("  {KEBAB_CASE_INSTRUCTIONS}  ")),
        TitleScenario::BlankPrompt => Some(" \n\t ".to_string()),
        TitleScenario::Suggestion | TitleScenario::ManualRename | TitleScenario::OverviewRename => {
            None
        }
    };
    let (event_tx, mut event_rx) = unbounded_channel();
    app.local_settings.tui.animations = false;
    app.app_event_tx = AppEventSender::new(event_tx);
    app.config.codex_home = codex_home.path().to_path_buf().abs();
    app.config.sqlite =
        codex_state::SqliteConfig::new_for_testing(codex_home.path().to_path_buf().abs());
    app.config.model = Some("gpt-5.2".to_string());
    app.config.model_provider_id = provider_id.to_string();
    app.config.model_provider = ModelProviderInfo {
        name: "Thread title test".to_string(),
        base_url: Some(format!("{}/v1", server.uri())),
        request_max_retries: Some(0),
        stream_max_retries: Some(0),
        ..ModelProviderInfo::default()
    };

    let mut tui = crate::tui::test_support::make_test_tui()?;
    let mut app_server = crate::start_embedded_app_server_for_picker(&app.config).await?;
    let started = app_server.start_thread(&app.config).await?;
    let thread_id = started.session.thread_id;
    app.bind_test_backend(app_server.backend_id());
    app.replace_chat_widget_with_app_server_thread(
        &mut tui,
        started,
        ThreadAttachPresentation::SessionLineage,
        /*initial_user_message*/ None,
    )
    .await?;
    assert_eq!(
        app.thread_views.current_key(),
        Some(app_server.backend_id().thread(thread_id))
    );
    app.ensure_thread_channel(thread_id)
        .store
        .lock()
        .await
        .turns
        .push(Turn {
            id: "existing-turn".to_string(),
            client_turn_id: None,
            root_turn_id: None,
            items: vec![ThreadItem::untimed(title_user_message(
                "user-message",
                user_message,
            ))],
            items_view: Default::default(),
            status: TurnStatus::Completed,
            error: None,
            started_at: None,
            completed_at: None,
            duration_ms: None,
        });
    while event_rx.try_recv().is_ok() {}

    app.chat_widget.apply_external_edit("/rename".to_string());
    app.chat_widget
        .handle_key_event(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    assert!(render_bottom_popup(&app.chat_widget, /*width*/ 80).contains("Generating"));

    enum TitleDriveEvent {
        Ui(Box<AppEvent>),
        Server(crate::app_server_session::AppServerSessionEvent),
        RequestStarted,
    }

    let mut renamed = false;
    let mut generated = false;
    let mut interrupted = false;
    let mut temporary_thread_id = None;
    loop {
        let event = tokio::time::timeout(std::time::Duration::from_secs(/*secs*/ 10), async {
            tokio::select! {
                event = event_rx.recv() => event.map(|event| TitleDriveEvent::Ui(Box::new(event))),
                event = app_server.next_event() => event.map(TitleDriveEvent::Server),
                () = async {
                    while response.requests().is_empty() {
                        tokio::time::sleep(std::time::Duration::from_millis(/*millis*/ 10)).await;
                    }
                }, if cancel && !renamed => Some(TitleDriveEvent::RequestStarted),
            }
        })
        .await?
        .ok_or_else(|| color_eyre::eyre::eyre!("title event stream ended"))?;

        match event {
            TitleDriveEvent::Ui(event) => {
                match event.as_ref() {
                    AppEvent::ThreadTitleStarted { result, .. } => {
                        temporary_thread_id =
                            Some(result.as_ref().expect("hidden title thread").clone());
                    }
                    AppEvent::GeneratedThreadTitle { result, .. } if !cancel => {
                        let response = result.as_deref().map_err(|error| {
                            color_eyre::eyre::eyre!("title helper failed: {error}")
                        })?;
                        assert_eq!(parse_thread_title(response).as_deref(), Some(title));
                        generated = true;
                    }
                    AppEvent::GeneratedThreadTitle { .. } => generated = true,
                    _ => {}
                }
                app.handle_event(&mut tui, &mut app_server, *event).await?;
            }
            TitleDriveEvent::Server(event) => {
                if let AppServerEvent::ServerNotification(notification) = &event.event
                    && let ServerNotification::ThreadStarted(started) = notification.as_ref()
                    && started.thread.ephemeral
                {
                    assert_eq!(
                        started.thread.thread_source,
                        Some(ThreadSource::Feature("thread_title".to_string())),
                    );
                }
                if let AppServerEvent::ServerNotification(notification) = &event.event
                    && let ServerNotification::TurnCompleted(completed) = notification.as_ref()
                    && Some(&completed.thread_id) == temporary_thread_id.as_ref()
                {
                    interrupted = completed.turn.status == TurnStatus::Interrupted;
                }
                app.handle_backend_event(&app_server, event).await;
            }
            TitleDriveEvent::RequestStarted => {
                // Close the suggestion prompt before renaming through another UI surface.
                app.chat_widget
                    .handle_key_event(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
                let name = "Keep this title".to_string();
                let event = match scenario {
                    TitleScenario::ManualRename => {
                        AppEvent::CodexOp(AppCommand::set_thread_name(name))
                    }
                    TitleScenario::OverviewRename => {
                        AppEvent::RenameAgentsOverviewThread { thread_id, name }
                    }
                    TitleScenario::Suggestion
                    | TitleScenario::CustomPrompt
                    | TitleScenario::BlankPrompt => unreachable!(),
                };
                app.handle_event(&mut tui, &mut app_server, event).await?;
                assert!(app.threads.pending_thread_titles.is_empty());
                let popup = render_bottom_popup(&app.chat_widget, /*width*/ 120);
                assert!(popup.contains("Keep this title"));
                if matches!(scenario, TitleScenario::ManualRename) {
                    insta::assert_snapshot!(
                        "manual_rename_cancels_thread_title",
                        normalize_snapshot_paths(popup)
                    );
                }
                renamed = true;
            }
        }
        if generated && (!cancel || interrupted) {
            break;
        }
    }

    if cancel {
        let expected_name = "Keep this title";
        assert_eq!(
            app.chat_widget.thread_name(),
            Some(expected_name.to_string())
        );
        assert_eq!(
            app_server
                .thread_read(thread_id, /*include_turns*/ false)
                .await?
                .name,
            Some(expected_name.to_string())
        );
        assert!(app.threads.pending_thread_titles.is_empty());
    } else {
        let popup = render_bottom_popup(&app.chat_widget, /*width*/ 80);
        assert!(popup.contains(title), "{popup}");
        if matches!(scenario, TitleScenario::CustomPrompt) {
            insta::assert_snapshot!(normalize_snapshot_paths(popup.clone()), @r"
              Name thread
              Suggested from this conversation

            › fix-login-timeout

              enter submit · esc back
            ");
        }
        assert!(!popup.contains("Generating a title suggestion"));
        assert_eq!(
            app_server
                .thread_read(thread_id, /*include_turns*/ false)
                .await?
                .name,
            None
        );
    }
    assert!(app.threads.temporary_structured_requests.is_empty());
    assert!(app.threads.pending_thread_titles.is_empty());

    let request = response.single_request();
    let prompts = request.message_input_texts("user");
    let instructions = if matches!(scenario, TitleScenario::CustomPrompt) {
        KEBAB_CASE_INSTRUCTIONS
    } else {
        EXPECTED_THREAD_TITLE_INSTRUCTIONS
    };
    assert!(
        prompts
            .iter()
            .any(|prompt| prompt.starts_with(instructions)),
        "{prompts:?}"
    );
    assert!(
        request
            .message_input_texts("user")
            .iter()
            .any(|prompt| prompt.contains(user_message))
    );

    app_server.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn canceled_thread_title_ignores_late_start_and_completion() -> color_eyre::Result<()> {
    let mut app = make_test_app().await;
    let mut app_server = crate::start_embedded_app_server_for_picker(&app.config).await?;
    let started = app_server.start_thread(&app.config).await?;
    let thread_id = started.session.thread_id;
    app.enqueue_primary_thread_session(started.session, started.turns)
        .await?;
    let hidden = app_server.start_thread(&app.config).await?;
    let temporary_thread_id = hidden.session.thread_id;
    let cancellation = CancellationToken::new();
    let request_id = uuid::Uuid::new_v4();
    app.threads
        .pending_thread_titles
        .insert((thread_id, request_id), cancellation.clone());

    app.try_submit_active_thread_op_via_app_server(
        &mut app_server,
        thread_id,
        &AppCommand::set_thread_name("Keep this title".to_string()),
    )
    .await?;
    assert!(cancellation.is_cancelled());
    assert!(app.threads.pending_thread_titles.is_empty());

    // A canceled producer must not clear a replacement request or launch its hidden turn.
    let replacement = CancellationToken::new();
    app.threads
        .pending_thread_titles
        .insert((thread_id, request_id), replacement.clone());
    let origin_handle = app_server.request_handle();
    app.on_thread_title_started(
        &mut app_server,
        origin_handle,
        thread_id,
        request_id,
        "prompt".to_string(),
        /*effort*/ None,
        Ok(temporary_thread_id.to_string()),
        cancellation.clone(),
    );
    assert!(app.threads.temporary_structured_requests.is_empty());
    let mut tui = crate::tui::test_support::make_test_tui()?;
    let backend_id = app_server.backend_id();
    app.handle_event(
        &mut tui,
        &mut app_server,
        AppEvent::GeneratedThreadTitle {
            backend_id,
            cancellation,
            thread_id,
            temporary_thread_id,
            request_id,
            result: Ok(r#"{"title":"Late title suggestion"}"#.to_string()),
        },
    )
    .await?;
    assert!(
        app.threads
            .pending_thread_titles
            .contains_key(&(thread_id, request_id))
    );
    assert!(!replacement.is_cancelled());
    assert_eq!(
        app_server
            .thread_read(thread_id, /*include_turns*/ false)
            .await?
            .name,
        Some("Keep this title".to_string()),
    );
    app_server.shutdown().await?;
    Ok(())
}

#[test]
fn recent_conversation_messages_escape_markup_and_ignore_commentary() {
    let items = vec![
        title_user_message("user-1", "  Investigate <flaky> & slow tests  "),
        title_agent_message(
            "commentary",
            "Checking files",
            Some(MessagePhase::Commentary),
        ),
        title_user_message("user-2", "Fix > flaky tests"),
        title_agent_message(
            "answer",
            "  Tests now pass  ",
            Some(MessagePhase::FinalAnswer),
        ),
    ];

    assert_eq!(
        recent_conversation_messages(&items),
        Some(
            "<conversation>\n<message role=\"user\">Investigate &lt;flaky&gt; &amp; slow tests</message>\n<message role=\"user\">Fix &gt; flaky tests</message>\n<message role=\"assistant\">Tests now pass</message>\n</conversation>"
                .to_string()
        )
    );
}

#[test]
fn recent_conversation_messages_strip_ide_context_before_escaping() {
    let ide_context = "x".repeat(THREAD_TITLE_PROMPT_MAX_BYTES + 1);
    let user_message = format!(
        "# Context from my IDE setup:\n{ide_context}\n## My request for Codex:\n\nEarlier request\n## My request for Codex:\n  Fix <login> & retries  "
    );
    let items = vec![title_user_message("user-1", &user_message)];

    assert_eq!(
        recent_conversation_messages(&items),
        Some(
            "<conversation>\n<message role=\"user\">Fix &lt;login&gt; &amp; retries</message>\n</conversation>"
                .to_string()
        )
    );
}

#[test]
fn recent_conversation_messages_keep_only_the_latest_substantive_items() {
    let items = (0..THREAD_TITLE_RECENT_MESSAGES + 2)
        .map(|index| title_user_message(&index.to_string(), &format!("message-{index}")))
        .collect::<Vec<_>>();

    let expected_messages = (2..THREAD_TITLE_RECENT_MESSAGES + 2)
        .map(|index| format!("<message role=\"user\">message-{index}</message>"))
        .collect::<Vec<_>>()
        .join("\n");

    assert_eq!(
        recent_conversation_messages(&items),
        Some(format!(
            "<conversation>\n{expected_messages}\n</conversation>"
        ))
    );
}

#[test]
fn recent_conversation_messages_require_substantive_content() {
    assert_eq!(recent_conversation_messages(&[]), None);

    let items = vec![
        title_user_message("blank", " \n\t "),
        title_agent_message("commentary", "Thinking", Some(MessagePhase::Commentary)),
    ];

    assert_eq!(recent_conversation_messages(&items), None);
}

#[test]
fn recent_conversation_prompt_trims_messages_and_prioritizes_latest_request() {
    let prompt = recent_conversation_thread_title_prompt(
        "  User: Fix login\nAssistant: Investigating the auth flow  \n",
        EXPECTED_THREAD_TITLE_INSTRUCTIONS,
    );

    assert_eq!(
        prompt,
        format!(
            "{EXPECTED_THREAD_TITLE_INSTRUCTIONS}\nPrioritize the current task and latest substantive user request.\n\nRecent conversation messages:\nUser: Fix login\nAssistant: Investigating the auth flow"
        )
    );
}

#[test]
fn recent_conversation_prompt_keeps_latest_unicode_characters() {
    let conversation = format!("discarded-{}x", "🚀".repeat(THREAD_TITLE_PROMPT_MAX_BYTES));
    let prompt =
        recent_conversation_thread_title_prompt(&conversation, EXPECTED_THREAD_TITLE_INSTRUCTIONS);
    let expected_instructions = format!(
        "{EXPECTED_THREAD_TITLE_INSTRUCTIONS}\nPrioritize the current task and latest substantive user request.\n\n"
    );
    let prefix = format!("{expected_instructions}Recent conversation messages:\n");
    let remaining_bytes = THREAD_TITLE_PROMPT_MAX_BYTES - prefix.len();
    let expected = format!("{}x", "🚀".repeat((remaining_bytes - 1) / '🚀'.len_utf8()));

    assert_eq!(
        prompt.rsplit_once("Recent conversation messages:\n"),
        Some((expected_instructions.as_str(), expected.as_str()))
    );
    assert!(prompt.len() <= THREAD_TITLE_PROMPT_MAX_BYTES);
}

#[test]
fn recent_conversation_prompt_preserves_latest_user_request_and_complete_markup() {
    let items = vec![
        title_user_message("user", "Fix <authentication> & login regressions"),
        title_agent_message(
            "assistant",
            &format!("{}&<>", "🚀".repeat(THREAD_TITLE_PROMPT_MAX_BYTES)),
            Some(MessagePhase::FinalAnswer),
        ),
    ];
    let conversation = recent_conversation_messages(&items).expect("substantive conversation");
    let prompt =
        recent_conversation_thread_title_prompt(&conversation, EXPECTED_THREAD_TITLE_INSTRUCTIONS);

    assert!(prompt.len() <= THREAD_TITLE_PROMPT_MAX_BYTES);
    assert!(prompt.contains("<conversation>\n"));
    assert!(prompt.contains("</conversation>"));
    assert!(prompt.contains(
        "<message role=\"user\">Fix &lt;authentication&gt; &amp; login regressions</message>"
    ));
    assert!(prompt.contains("<message role=\"assistant\">"));
    assert_eq!(prompt.matches("<message role=").count(), 2);
    assert_eq!(prompt.matches("</message>").count(), 2);
}

#[test]
fn recent_conversation_prompt_never_splits_an_escaped_markup_entity() {
    let items = vec![title_user_message(
        "user",
        &"<&>".repeat(THREAD_TITLE_PROMPT_MAX_BYTES),
    )];
    let conversation = recent_conversation_messages(&items).expect("substantive conversation");
    let prompt =
        recent_conversation_thread_title_prompt(&conversation, EXPECTED_THREAD_TITLE_INSTRUCTIONS);

    assert!(prompt.len() <= THREAD_TITLE_PROMPT_MAX_BYTES);
    let text = conversation
        .strip_prefix("<conversation>\n<message role=\"user\">")
        .and_then(|text| text.strip_suffix("</message>\n</conversation>"))
        .expect("complete message markup");
    for fragment in text.split('&').skip(/*n*/ 1) {
        assert!(
            fragment.starts_with("lt;")
                || fragment.starts_with("gt;")
                || fragment.starts_with("amp;")
        );
    }
}

#[test]
fn custom_naming_instructions_preserve_the_selected_conversation() {
    let items = vec![
        title_user_message("user", "Fix <authentication> & login regressions"),
        title_agent_message(
            "assistant",
            &"🚀".repeat(THREAD_TITLE_PROMPT_MAX_BYTES),
            Some(MessagePhase::FinalAnswer),
        ),
    ];
    let conversation = recent_conversation_messages(&items).expect("substantive conversation");
    let instructions = format!(
        "{KEBAB_CASE_INSTRUCTIONS}\n{}",
        "Keep names relevant. ".repeat(THREAD_TITLE_PROMPT_MAX_BYTES)
    );
    let prompt = recent_conversation_thread_title_prompt(&conversation, &instructions);

    assert_eq!(
        prompt,
        format!(
            "{instructions}\nPrioritize the current task and latest substantive user request.\n\nRecent conversation messages:\n{conversation}"
        )
    );
}

#[test]
fn normalizes_generated_title_whitespace() {
    assert_eq!(
        parse_thread_title(r#"{"title":"  Fix  \n\t login   errors  "}"#),
        Some("Fix login errors".to_string())
    );
}

#[test]
fn removes_wrapping_quotes_and_trailing_punctuation_from_generated_titles() {
    for title in [
        r#""Fix login errors!""#,
        "'Fix login errors?'",
        "`Fix login errors.`",
        "“Fix login errors!”",
    ] {
        let response = serde_json::json!({ "title": title }).to_string();

        assert_eq!(
            parse_thread_title(&response),
            Some("Fix login errors".to_string()),
            "response: {response}"
        );
    }
}

#[test]
fn preserves_meaningful_leading_punctuation_in_generated_titles() {
    for (title, expected) in [
        (".NET migration.", ".NET migration"),
        ("!important styling!", "!important styling"),
    ] {
        let response = serde_json::json!({ "title": title }).to_string();

        assert_eq!(
            parse_thread_title(&response),
            Some(expected.to_string()),
            "response: {response}"
        );
    }
}

#[test]
fn rejects_invalid_or_empty_generated_titles() {
    for response in [
        "",
        "not json",
        "null",
        "true",
        "42",
        "[]",
        r#"["title"]"#,
        r#""plain title""#,
        "{}",
        r#"{"title":7}"#,
        r#"{"title":"valid","extra":true}"#,
        r#"{"title":""}"#,
        r#"{"title":"  \t  "}"#,
    ] {
        assert_eq!(parse_thread_title(response), None, "response: {response}");
    }
}

#[test]
fn truncates_generated_titles_without_splitting_unicode() {
    let expected = "🚀".repeat(THREAD_TITLE_MAX_CHARS);
    let response = serde_json::json!({ "title": format!("{expected}x") }).to_string();

    assert_eq!(parse_thread_title(&response), Some(expected));
}

fn title_user_message(id: &str, text: &str) -> ThreadItemPayload {
    ThreadItemPayload::UserMessage {
        id: id.to_string(),
        client_id: None,
        content: vec![UserInput::Text {
            text: text.to_string(),
            text_elements: Vec::new(),
        }],
    }
}

fn title_agent_message(id: &str, text: &str, phase: Option<MessagePhase>) -> ThreadItemPayload {
    ThreadItemPayload::AgentMessage {
        moderation: None,
        inter_agent_source: None,
        id: id.to_string(),
        text: text.to_string(),
        phase,
        memory_citation: None,
        attribution: None,
        input: None,
        delivery: None,
        questions: None,
    }
}

#[tokio::test]
async fn failed_thread_title_requests_are_removed() -> color_eyre::Result<()> {
    let mut app = make_test_app().await;
    let mut app_server = crate::start_embedded_app_server_for_picker(&app.config).await?;
    let started = app_server.start_thread(&app.config).await?;
    let thread_id = started.session.thread_id;
    app.enqueue_primary_thread_session(started.session, started.turns)
        .await?;
    let request_id = uuid::Uuid::new_v4();
    let second_request_id = uuid::Uuid::new_v4();
    app.threads.pending_thread_titles.extend([
        ((thread_id, request_id), CancellationToken::new()),
        ((thread_id, second_request_id), CancellationToken::new()),
    ]);

    let origin_handle = app_server.request_handle();
    app.on_thread_title_started(
        &mut app_server,
        origin_handle,
        thread_id,
        request_id,
        "prompt".to_string(),
        /*effort*/ None,
        Err("startup failed".to_string()),
        CancellationToken::new(),
    );
    let origin_handle = app_server.request_handle();
    app.on_thread_title_started(
        &mut app_server,
        origin_handle,
        thread_id,
        second_request_id,
        "prompt".to_string(),
        /*effort*/ None,
        Ok("invalid-thread-id".to_string()),
        CancellationToken::new(),
    );
    assert!(app.threads.pending_thread_titles.is_empty());

    let mut tui = crate::tui::test_support::make_test_tui()?;
    app.threads
        .pending_thread_titles
        .insert((thread_id, request_id), CancellationToken::new());
    let second = app_server.start_thread(&app.config).await?;
    let second_id = second.session.thread_id;
    app.ensure_thread_channel(second_id)
        .store
        .lock()
        .await
        .set_session(second.session, second.turns);
    app.select_agent_thread(&mut tui, &mut app_server, second_id)
        .await?;
    app.render_chat_widget_frame(
        &mut tui,
        ratatui::layout::Size::new(/*width*/ 120, /*height*/ 30),
    )?;
    app.select_agent_thread(&mut tui, &mut app_server, thread_id)
        .await?;
    app.render_chat_widget_frame(
        &mut tui,
        ratatui::layout::Size::new(/*width*/ 120, /*height*/ 30),
    )?;
    let backend_id = app_server.backend_id();
    app.handle_event(
        &mut tui,
        &mut app_server,
        AppEvent::GeneratedThreadTitle {
            backend_id,
            cancellation: CancellationToken::new(),
            thread_id,
            temporary_thread_id: codex_protocol::ThreadId::new(),
            request_id,
            result: Err("generation failed".to_string()),
        },
    )
    .await?;
    assert!(app.threads.pending_thread_titles.is_empty());
    app_server.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn title_helper_conflict_preserves_existing_owner() -> color_eyre::Result<()> {
    let mut app = make_test_app().await;
    let mut source = crate::start_embedded_app_server_for_picker(&app.config).await?;
    let hidden = source.start_thread(&app.config).await?;
    let helper = hidden.session.thread_id;
    let foreign = crate::backend_id::BackendId::new();
    assert!(app.backend_registry.observe(foreign, helper));
    let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
    app.threads
        .temporary_structured_requests
        .insert(helper, (TemporaryThreadKind::Title, sender));
    let origin = source.request_handle();
    app.on_thread_title_started(
        &mut source,
        origin,
        ThreadId::new(),
        uuid::Uuid::new_v4(),
        "private source prompt".into(),
        /*effort*/ None,
        Ok(helper.to_string()),
        CancellationToken::new(),
    );
    assert_eq!(app.backend_registry.owner(helper), Some(foreign));
    assert!(!receiver.is_closed());
    assert!(receiver.try_recv().is_err());
    Ok(())
}
