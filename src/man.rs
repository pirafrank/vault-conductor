//! Man page generation using `clap_mangen`.
//!
//! Renders a single man page with one `.SS` subsection per subcommand,
//! invoked by the hidden `--generate-man DIR` flag.

use std::fs;
use std::io::Write;
use std::path::Path;

use anyhow::{Context, Result};
use clap::{ArgAction, Command};
use clap_mangen::Man;

/// Renders a single clap subcommand as a `.SS` man-page section into `buf`.
fn render_subcommand_section(sub: &Command, buf: &mut Vec<u8>) -> Result<()> {
    writeln!(buf, ".SS \"{}\"", sub.get_name())?;

    // Description
    if let Some(about) = sub.get_about() {
        writeln!(buf, "{}", about)?;
    }
    writeln!(buf)?;

    // Arguments / options; skip the auto-generated help flag
    let args: Vec<_> = sub
        .get_arguments()
        .filter(|arg| arg.get_id().as_str() != "help")
        .collect();

    for arg in args {
        writeln!(buf, ".TP")?;

        let mut opt_str = String::new();
        if let Some(s) = arg.get_short() {
            opt_str.push_str(&format!("\\fB-{}\\fR", s));
        }
        if let Some(l) = arg.get_long() {
            if !opt_str.is_empty() {
                opt_str.push_str(", ");
            }
            opt_str.push_str(&format!("\\fB--{}\\fR", l));
        }

        // Flag-style actions take no value; everything else may take one
        let takes_value = !matches!(
            arg.get_action(),
            ArgAction::SetTrue
                | ArgAction::SetFalse
                | ArgAction::Help
                | ArgAction::Version
                | ArgAction::Count
        );
        if opt_str.is_empty() {
            // Positional argument
            opt_str.push_str(&format!("\\fI<{}>\\fR", arg.get_id()));
        } else if takes_value && let Some(val_names) = arg.get_value_names() {
            for val in val_names {
                opt_str.push_str(&format!(" \\fI<{}>\\fR", val));
            }
        }

        writeln!(buf, "{}", opt_str)?;
        if let Some(help) = arg.get_help() {
            writeln!(buf, "{}", help)?;
        }
    }

    Ok(())
}

/// Renders the CLI man page into `output_dir/<bin-name>.1`, including one
/// `.SS` subsection per subcommand in a single file.
pub fn generate_man_page(cmd: &Command, output_dir: &Path) -> Result<()> {
    fs::create_dir_all(output_dir).with_context(|| {
        format!(
            "Failed to create man page output directory: {}",
            output_dir.display()
        )
    })?;
    let mut cmd = cmd.clone();
    cmd.build();

    // Hide subcommands on the rendered page so clap_mangen omits its default
    // cross-reference table; detailed subsections are appended below instead.
    let mut main_cmd = cmd.clone();
    for sub in main_cmd.get_subcommands_mut() {
        *sub = std::mem::take(sub).hide(true);
    }

    let mut buffer = Vec::new();
    Man::new(main_cmd)
        .render(&mut buffer)
        .context("Failed to render man page")?;

    writeln!(buffer, ".SH \"SUBCOMMANDS\"")?;
    for sub in cmd.get_subcommands().filter(|s| !s.is_hide_set()) {
        render_subcommand_section(sub, &mut buffer).with_context(|| {
            format!("Failed to render section for subcommand {}", sub.get_name())
        })?;
    }

    let output_path = output_dir.join(format!("{}.1", env!("CARGO_PKG_NAME")));
    fs::write(&output_path, buffer)
        .with_context(|| format!("Failed to write man page: {}", output_path.display()))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::Cli;
    use clap::CommandFactory;

    /// The generated page must contain the custom SUBCOMMANDS section and a
    /// subsection for every visible subcommand of the real CLI definition.
    #[test]
    fn test_man_page_contains_subcommand_sections() {
        let out_dir =
            std::env::temp_dir().join(format!("vault-conductor-man-test-{}", std::process::id()));
        generate_man_page(&Cli::command(), &out_dir).expect("man page generation failed");

        let content = fs::read_to_string(out_dir.join("vault-conductor.1")).expect("read man page");
        assert!(content.contains(".SH \"SUBCOMMANDS\""));
        for sub in Cli::command().get_subcommands() {
            assert!(
                content.contains(&format!(".SS \"{}\"", sub.get_name())),
                "missing subsection for subcommand {}",
                sub.get_name()
            );
        }

        fs::remove_dir_all(&out_dir).ok();
    }
}
