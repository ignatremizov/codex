use super::*;
use crate::terminal_hyperlinks::visible_lines;
use pretty_assertions::assert_eq;

#[test]
fn preview_caps_wrapped_output_and_counts_hidden_logical_lines() {
    let lines = [
        "first",
        "https://example.test/a/very/long/path/that/exceeds/the/preview",
        "last",
    ];
    let mut preview = ToolOutputPreview::new(/*width*/ 16, /*omitted*/ 7);
    for line in lines {
        preview.push_line(Line::from(line));
    }
    let preview = visible_lines(preview.finish_hyperlink_lines());
    assert_eq!(preview.len(), PREVIEW_LINES + 1);
    assert!(
        preview[..PREVIEW_LINES]
            .iter()
            .all(|line| line.width() <= 16)
    );
    insta::assert_snapshot!(
        preview
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("\n")
    );
}

#[test]
fn preview_preserves_short_output_and_blank_lines() {
    let lines = vec!["first".red().into(), Line::default(), "last".dim().into()];
    let mut preview = ToolOutputPreview::new(/*width*/ 40, /*omitted*/ 0);
    for line in lines.clone() {
        preview.push_line(line);
    }
    assert_eq!(visible_lines(preview.finish_hyperlink_lines()), lines);
}

#[test]
fn preview_preserves_hyperlinks_and_original_logical_source() {
    let line = Line::from("one   two three four five".red());
    let source = LogicalLineSource::from_line(&line);
    let destination = "https://example.test/original".to_owned();
    let mut preview = ToolOutputPreview::new(/*width*/ 6, /*omitted*/ 0);
    preview.push_hyperlink_line(HyperlinkLine {
        line,
        hyperlinks: vec![TerminalHyperlink::web(
            /*columns*/ 0..24,
            destination.clone(),
        )],
        source: Some(source.clone()),
    });
    let preview = preview.finish_hyperlink_lines();
    assert_eq!(
        preview[..PREVIEW_LINES]
            .iter()
            .map(|line| (
                line.line.clone(),
                line.hyperlinks.clone(),
                line.source.clone()
            ))
            .collect::<Vec<_>>(),
        [("one", 0..3), ("two", 6..9), ("three", 10..15)]
            .into_iter()
            .map(|(text, range)| {
                let mut source = source.clone();
                source.range = range;
                (
                    Line::from(text.red()),
                    vec![TerminalHyperlink::web(
                        /*columns*/ 0..text.len(),
                        destination.clone(),
                    )],
                    Some(source),
                )
            })
            .collect::<Vec<_>>(),
    );
    assert_eq!(
        (
            preview[PREVIEW_LINES].source.clone(),
            preview[PREVIEW_LINES].hyperlinks.clone()
        ),
        (None, Vec::new()),
    );
}

#[test]
fn preview_counts_newline_dense_output() {
    let mut preview = ToolOutputPreview::new(/*width*/ 40, /*omitted*/ 0);
    for line in std::iter::repeat_n(Line::default(), /*n*/ 100_000) {
        preview.push_line(line);
    }
    let preview = visible_lines(preview.finish_hyperlink_lines());
    assert_eq!(
        preview.iter().map(ToString::to_string).collect::<Vec<_>>(),
        ["", "", "", "+99997 lines (⌃t to view transcript)"],
    );
}

#[test]
fn preview_caps_combining_text_across_styled_spans() {
    let marks = "\u{301}".repeat(MAX_PREVIEW_LINE_BYTES / 4);
    let mut preview = ToolOutputPreview::new(/*width*/ 80, /*omitted*/ 0);
    for line in [
        Line::from(vec!["e".red(), marks.clone().dim(), marks.clone().blue()]),
        "later".into(),
    ] {
        preview.push_line(line);
    }
    let preview = preview.finish_hyperlink_lines();
    let expected_line = Line::from(vec![
        "e".red(),
        marks.clone().dim(),
        marks[..marks.len() - 2].blue(),
    ]);
    assert_eq!(
        preview[0].source,
        Some(LogicalLineSource::from_line(&expected_line)),
    );
    assert_eq!(
        visible_lines(preview),
        vec![
            expected_line,
            "+2 lines (⌃t to view transcript)".dim().into()
        ],
    );
}

#[test]
fn command_preview_matches_streamed_and_completed_output() {
    use crate::exec_cell::CommandOutput;
    use crate::exec_cell::new_active_exec_command;
    use crate::history_cell::HistoryCell;
    use codex_app_server_protocol::CommandExecutionSource;
    use std::time::Duration;

    let mut cell = new_active_exec_command(
        crate::exec_cell::ActiveExecCall {
            call_id: "call-preview".into(),
            command: vec!["bash".into(), "-lc".into(), "echo output".into()],
            parsed: Vec::new(),
            source: CommandExecutionSource::Agent,
            user_shell_response_handling: None,
            interaction_input: None,
        },
        /*animations_enabled*/ false,
    );
    let output = "first\nsecond\nthird\nupdating\r\x1b[Kfourth\r\nfifth\n";
    cell.append_output("call-preview", output);
    let live = cell.display_lines(/*width*/ 80);
    cell.complete_call(
        "call-preview",
        CommandOutput::new(/*exit_code*/ 0, output.into()),
        Duration::ZERO,
    );
    let completed = cell.display_lines(/*width*/ 80);
    assert_eq!(&live[1..], &completed[1..]);
    insta::assert_snapshot!(format!(
        "history:\n{}\n\ncompact:\n{}\n\ntranscript:\n{}",
        completed
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("\n"),
        visible_lines(cell.compact_hyperlink_lines(/*width*/ 80))
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("\n"),
        cell.transcript_lines(/*width*/ 80)
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("\n"),
    ));
}

#[test]
fn command_preview_links_every_fragment_of_a_bare_url() {
    use crate::exec_cell::ActiveExecCall;
    use crate::exec_cell::CommandOutput;
    use crate::exec_cell::new_active_exec_command;
    use crate::history_cell::HistoryCell;
    use codex_app_server_protocol::CommandExecutionSource;
    use std::time::Duration;

    let mut cell = new_active_exec_command(
        ActiveExecCall {
            call_id: "call-preview".into(),
            command: vec!["bash".into(), "-lc".into(), "echo output".into()],
            parsed: Vec::new(),
            source: CommandExecutionSource::UnifiedExecStartup,
            user_shell_response_handling: None,
            interaction_input: None,
        },
        /*animations_enabled*/ false,
    );
    let url = "https://example.test/reports/alpha-bravo-charlie-delta-echo-foxtrot";
    cell.complete_call(
        "call-preview",
        CommandOutput::new(/*exit_code*/ 0, url.into()),
        Duration::ZERO,
    );
    let rows = cell.display_hyperlink_lines(/*width*/ 40);
    let mut fragments = Vec::new();
    for row in rows {
        for link in row.hyperlinks {
            assert_eq!(link.terminal_destination().as_deref(), Some(url));
            fragments.push(
                row.line
                    .to_string()
                    .chars()
                    .skip(link.columns.start)
                    .take(link.columns.len())
                    .collect::<String>(),
            );
        }
    }
    assert!(fragments.len() > 1);
    assert_eq!(fragments.concat(), url);
}

#[test]
fn bounded_preview_does_not_invent_a_destination_for_a_partial_url() {
    let text = format!("https://example.test/{}", "a".repeat(200));
    let mut preview = ToolOutputPreview::new(/*width*/ 40, /*omitted*/ 0);
    preview.push_line(Line::from(text));
    let rows = preview.finish_hyperlink_lines();
    assert!(rows.iter().all(|row| row.hyperlinks.is_empty()));
}
