//! `encore telemetry`, and the notice that tells a new install it exists.
//!
//! Wording and layout match the Go CLI.

use anyhow::Result;
use clap::{Args, Subcommand};
use console::Style;

use super::config::{Config, Overrides};

/// Where to read about what is collected.
const DOCS_URL: &str = "https://encore.dev/docs/telemetry";

/// `encore telemetry`: reports the current telemetry status.
#[derive(Args)]
pub struct TelemetryArgs {
    /// Also show this install's anonymous ID
    #[arg(short, long, global = true)]
    verbose: bool,

    #[command(subcommand)]
    command: Option<TelemetryCommands>,
}

#[derive(Subcommand)]
enum TelemetryCommands {
    /// Disable telemetry reporting
    Disable,
    /// Enable telemetry reporting
    Enable,
}

/// Runs `encore telemetry`, changing the setting first if asked to.
///
/// Nothing to tell a running daemon: it reads the file for every event.
pub fn run(args: TelemetryArgs) -> Result<()> {
    let client = super::global()
        .ok_or_else(|| anyhow::anyhow!("could not find the Encore config directory"))?;
    let telemetry = &client.telemetry;
    let config = match args.command {
        None => telemetry.store.load(),
        Some(TelemetryCommands::Enable) => telemetry.update(|config| config.set_enabled(true)),
        Some(TelemetryCommands::Disable) => telemetry.update(|config| config.set_enabled(false)),
    };
    print!(
        "{}",
        status(
            &config,
            telemetry.overrides,
            args.verbose,
            crate::term::colors_enabled_stdout()
        )
    );
    Ok(())
}

/// The status report.
///
/// Reports what is in effect, not just what the file says: with
/// `DISABLE_ENCORE_TELEMETRY=1` set, telemetry is disabled whatever was just
/// enabled.
fn status(config: &Config, overrides: Overrides, verbose: bool, styled: bool) -> String {
    let style = |style: Style| style.force_styling(styled);
    let enabled = style(Style::new().green()).apply_to("Enabled").to_string();
    let disabled = style(Style::new().red()).apply_to("Disabled").to_string();

    let mut items = vec![(
        "Status",
        if config.effective_enabled(overrides) {
            enabled.clone()
        } else {
            disabled
        },
    )];
    if verbose {
        items.push(("Install ID", config.anon_id.clone()));
    }
    if config.effective_debug(overrides) {
        items.push(("Debug", enabled));
    }
    let width = items.iter().map(|(key, _)| key.len()).max().unwrap_or(0);

    let mut out = format!(
        "{}\n\n",
        style(Style::new().bold()).apply_to("Encore Telemetry")
    );
    for (key, value) in items {
        out.push_str(&format!(
            "{key}: {:pad$}{value}\n",
            "",
            pad = width - key.len()
        ));
    }
    out.push_str(&format!(
        "\nLearn more: {}\n",
        style(Style::new().underlined()).apply_to(DOCS_URL)
    ));
    out
}

/// Tells a new install that it reports telemetry, and how to stop it.
///
/// To stderr, unlike the Go CLI's stdout: it is shown on whichever command
/// happens to run first, and on stdout it would land in the middle of that
/// command's `--json` or piped output.
pub(super) fn print_notice() {
    eprint!("{}", notice(crate::term::colors_enabled_stderr()));
}

fn notice(styled: bool) -> String {
    let bold = Style::new().bold().force_styling(styled);
    let yellow = Style::new().yellow().force_styling(styled);
    format!(
        "\n{}: This CLI tool collects usage data to help us improve Encore.\n      You can disable this by running '{}'.\n\n",
        bold.apply_to("Note"),
        yellow.apply_to("encore telemetry disable"),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config() -> Config {
        Config {
            enabled: true,
            anon_id: "7c9e6679-7425-40de-944b-e07fc1f90ae7".to_owned(),
            ..Config::default()
        }
    }

    #[test]
    fn the_status_matches_the_go_cli() {
        assert_eq!(
            status(&config(), Overrides::default(), false, false),
            "Encore Telemetry\n\nStatus: Enabled\n\nLearn more: https://encore.dev/docs/telemetry\n"
        );
    }

    #[test]
    fn verbose_shows_the_install_id_aligned() {
        assert_eq!(
            status(&config(), Overrides::default(), true, false),
            "Encore Telemetry\n\n\
             Status:     Enabled\n\
             Install ID: 7c9e6679-7425-40de-944b-e07fc1f90ae7\n\n\
             Learn more: https://encore.dev/docs/telemetry\n"
        );
    }

    #[test]
    fn debug_is_shown_only_when_on() {
        let overrides = Overrides {
            disabled: false,
            debug: true,
        };
        assert!(status(&config(), overrides, false, false).contains("Debug:  Enabled\n"));
    }

    #[test]
    fn the_disable_variable_reads_as_disabled() {
        let overrides = Overrides {
            disabled: true,
            debug: false,
        };
        assert!(status(&config(), overrides, false, false).contains("Status: Disabled\n"));
    }

    #[test]
    fn the_notice_matches_the_go_cli() {
        assert_eq!(
            notice(false),
            "\nNote: This CLI tool collects usage data to help us improve Encore.\n      You can disable this by running 'encore telemetry disable'.\n\n"
        );
    }
}
