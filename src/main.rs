mod collector;
mod db;
mod report;
mod sampler;
mod stats;
mod tui;

use std::path::PathBuf;
use std::process::ExitCode;

use clap::{Args, Parser, Subcommand};

use crate::db::DEFAULT_DB_PATH;
use crate::stats::TimeRange;

#[derive(Debug, Parser)]
#[command(
    name = "argus",
    version,
    about = "Lightweight local Linux system metrics collector and TUI",
    args_conflicts_with_subcommands = true
)]
struct Cli {
    #[command(subcommand)]
    command: Option<Command>,

    #[command(flatten)]
    tui: TuiArgs,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Launch interactive TUI dashboard (default when no subcommand is given)
    Tui(TuiArgs),
    /// Run background metrics collector daemon
    Collect(CollectArgs),
    /// Print plain-text metrics summary report
    Report(ReportArgs),
}

#[derive(Debug, Args)]
struct TuiArgs {
    /// Path to SQLite metrics database
    #[arg(long, env = "ARGUS_DB", default_value = DEFAULT_DB_PATH)]
    db: PathBuf,
}

#[derive(Debug, Args)]
struct CollectArgs {
    /// Path to SQLite metrics database
    #[arg(long, env = "ARGUS_DB", default_value = DEFAULT_DB_PATH)]
    db: PathBuf,
}

#[derive(Debug, Args)]
struct ReportArgs {
    /// Path to SQLite metrics database
    #[arg(long, env = "ARGUS_DB", default_value = DEFAULT_DB_PATH)]
    db: PathBuf,

    /// History range to summarize
    #[arg(long, value_enum, default_value_t = TimeRange::D7)]
    range: TimeRange,

    /// Include per-day P95 and total traffic breakdown
    #[arg(long)]
    daily: bool,
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    let result = match cli.command {
        None => tui::run_tui(&cli.tui.db),
        Some(Command::Tui(args)) => tui::run_tui(&args.db),
        Some(Command::Collect(args)) => collector::run_collector(&args.db),
        Some(Command::Report(args)) => {
            report::run_report(&args.db, args.range, args.daily)
        }
    };

    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("error: {e}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_cli_default_tui_and_subcommands() {
        let cli = Cli::try_parse_from(["argus"]).unwrap();
        assert!(cli.command.is_none());
        assert_eq!(cli.tui.db, PathBuf::from(DEFAULT_DB_PATH));

        let cli = Cli::try_parse_from(["argus", "--db", "/tmp/a.db"]).unwrap();
        assert!(cli.command.is_none());
        assert_eq!(cli.tui.db, PathBuf::from("/tmp/a.db"));

        let cli =
            Cli::try_parse_from(["argus", "collect", "--db", "/tmp/test.db"])
                .unwrap();
        match cli.command {
            Some(Command::Collect(a)) => {
                assert_eq!(a.db, PathBuf::from("/tmp/test.db"));
            }
            _ => panic!("expected collect subcommand"),
        }

        let cli = Cli::try_parse_from([
            "argus", "report", "--range", "6m", "--daily",
        ])
        .unwrap();
        match cli.command {
            Some(Command::Report(a)) => {
                assert_eq!(a.range, TimeRange::M6);
                assert!(a.daily);
            }
            _ => panic!("expected report subcommand"),
        }
    }
}
