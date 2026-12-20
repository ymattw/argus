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

    /// Open directly in history view for this range (default: Live mode)
    #[arg(long, value_enum)]
    range: Option<TimeRange>,

    /// Network interface override (default: auto-detect from /proc/net/route)
    #[arg(long)]
    iface: Option<String>,

    /// CPU P95 threshold percentage for OK/LOW highlight
    #[arg(long, default_value_t = 20.0)]
    threshold: f64,

    /// Display timestamps and daily grouping in UTC instead of local time
    #[arg(long)]
    utc: bool,
}

#[derive(Debug, Args)]
struct CollectArgs {
    /// Path to SQLite metrics database
    #[arg(long, env = "ARGUS_DB", default_value = DEFAULT_DB_PATH)]
    db: PathBuf,

    /// Sampling interval in seconds
    #[arg(long, default_value_t = 60)]
    interval: u64,

    /// Number of days to retain historical samples
    #[arg(long, default_value_t = 365)]
    retention_days: u64,

    /// Network interface override (default: auto-detect from /proc/net/route)
    #[arg(long)]
    iface: Option<String>,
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

    /// Group and display dates in UTC instead of local time
    #[arg(long)]
    utc: bool,

    /// CPU P95 threshold percentage for OK/LOW status
    #[arg(long, default_value_t = 20.0)]
    threshold: f64,
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    let result = match cli.command {
        None => tui::run_tui(
            &cli.tui.db,
            cli.tui.range,
            cli.tui.iface,
            cli.tui.threshold,
            cli.tui.utc,
        ),
        Some(Command::Tui(args)) => tui::run_tui(
            &args.db,
            args.range,
            args.iface,
            args.threshold,
            args.utc,
        ),
        Some(Command::Collect(args)) => collector::run_collector(
            &args.db,
            args.interval,
            args.retention_days,
            args.iface.as_deref(),
        ),
        Some(Command::Report(args)) => report::run_report(
            &args.db,
            args.range,
            args.daily,
            args.utc,
            args.threshold,
        ),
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
        assert_eq!(cli.tui.range, None);
        assert_eq!(cli.tui.threshold, 20.0);

        let cli = Cli::try_parse_from([
            "argus",
            "--range",
            "24h",
            "--threshold",
            "15",
            "--utc",
        ])
        .unwrap();
        assert!(cli.command.is_none());
        assert_eq!(cli.tui.range, Some(TimeRange::H24));
        assert_eq!(cli.tui.threshold, 15.0);
        assert!(cli.tui.utc);

        let cli = Cli::try_parse_from([
            "argus",
            "collect",
            "--db",
            "/tmp/test.db",
            "--interval",
            "30",
            "--retention-days",
            "90",
            "--iface",
            "ens3",
        ])
        .unwrap();
        match cli.command {
            Some(Command::Collect(a)) => {
                assert_eq!(a.db, PathBuf::from("/tmp/test.db"));
                assert_eq!(a.interval, 30);
                assert_eq!(a.retention_days, 90);
                assert_eq!(a.iface.as_deref(), Some("ens3"));
            }
            _ => panic!("expected collect subcommand"),
        }

        let cli = Cli::try_parse_from([
            "argus", "report", "--range", "30d", "--daily", "--utc",
        ])
        .unwrap();
        match cli.command {
            Some(Command::Report(a)) => {
                assert_eq!(a.range, TimeRange::D30);
                assert!(a.daily);
                assert!(a.utc);
            }
            _ => panic!("expected report subcommand"),
        }
    }
}
