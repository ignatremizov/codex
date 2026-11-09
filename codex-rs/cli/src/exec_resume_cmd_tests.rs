use super::ResumeRoute;
use super::applies;
use super::prepare_route;
use crate::MultitoolCli;
use crate::Subcommand;
use crate::prepend_config_flags;
use clap::Parser;
use pretty_assertions::assert_eq;

#[test]
fn ordinary_input_uses_shared_resume_but_native_options_are_not_discarded() -> anyhow::Result<()> {
    for (flags, expected) in [
        (&[][..], ResumeRoute::Shared),
        (&["--json", "-o", "final.txt"], ResumeRoute::Shared),
        (
            &["--json", "-c", r#"model_provider="mock""#],
            ResumeRoute::Native,
        ),
        (&["--model", "gpt-5.5"], ResumeRoute::Native),
        (&["--output-schema", "schema.json"], ResumeRoute::Native),
    ] {
        let parsed = MultitoolCli::try_parse_from(
            ["codex", "exec"]
                .into_iter()
                .chain(flags.iter().copied())
                .chain(["resume", "existing-thread", "continue"]),
        )?;
        let Some(Subcommand::Exec(mut exec)) = parsed.subcommand else {
            anyhow::bail!("expected exec subcommand");
        };
        let mut interactive = parsed.interactive;
        prepend_config_flags(&mut exec.config_overrides, parsed.config_overrides);
        exec.shared.inherit_exec_root_options(&interactive.shared);
        assert!(applies(&exec));
        assert_eq!(
            prepare_route(&exec, &mut interactive)?,
            expected,
            "{flags:?}"
        );
    }
    Ok(())
}
