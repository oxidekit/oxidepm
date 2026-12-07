//! OxidePM CLI - Process manager written in Rust for any runtime, with adapter support

#[cfg(not(target_os = "linux"))]
compile_error!("OxidePM supports Linux only");

use std::io::{self, IsTerminal};

use anyhow::Result;
use clap::FromArgMatches;
use tracing_subscriber::{layer::SubscriberExt, util::SubscriberInitExt};

mod cli;
mod commands;
mod output;
mod style;
mod table;

use cli::{Cli, Commands, DryRun, ImportCommand, PolicyCommands};
use commands::*;

#[tokio::main]
async fn main() -> Result<()> {
    let args: Vec<_> = std::env::args_os().collect();
    let mut command = cli::command();
    let parsed = command
        .try_get_matches_from_mut(&args)
        .and_then(|matches| Cli::from_arg_matches(&matches).map_err(|e| e.format(&mut command)));
    let cli = match parsed {
        Ok(cli) => cli,
        Err(e) if !e.use_stderr() => e.exit(),
        Err(e) => {
            // Built-in commands can take native paths. Adapter verbs require text arguments.
            let args: Vec<_> = args
                .into_iter()
                .skip(1)
                .enumerate()
                .map(|(index, arg)| {
                    arg.into_string().unwrap_or_else(|_| {
                        eprintln!("error: argument {} is not valid UTF-8", index + 1);
                        std::process::exit(2);
                    })
                })
                .collect();
            if e.kind() == clap::error::ErrorKind::InvalidSubcommand {
                commands::verb::fallback(e, &args).await;
            }
            if let Some(hint) = cli::removed_start_flag_hint(&e, &args) {
                let _ = e.print();
                eprintln!("\n{hint}");
                std::process::exit(2);
            }
            e.exit();
        }
    };

    // Set JSON output mode if requested
    output::set_json_mode(cli.json);

    // --dry-run is refused where it cannot be honoured: a flag that is silently ignored would
    // run the command for real
    if cli.dry_run {
        let name = cli.command.name();
        let refusal = match cli.command.dry_run() {
            DryRun::Plan | DryRun::Own => None,
            DryRun::ReadOnly => Some(format!(
                "'oxidepm {name}' only reads, so --dry-run has nothing to rehearse. Run it without --dry-run"
            )),
            DryRun::None => Some(format!(
                "'oxidepm {name}' has no --dry-run yet. Nothing was run"
            )),
        };
        if let Some(message) = refusal {
            output::print_failure(&message);
            std::process::exit(2);
        }
    }
    let dry_run = cli.dry_run;
    commands::set_dry_run(dry_run);

    let log_level = match cli.verbose {
        0 => "warn",
        1 => "info",
        2 => "debug",
        _ => "trace",
    };

    tracing_subscriber::registry()
        .with(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| format!("oxidepm={}", log_level).into()),
        )
        .with(
            // Logs go to stderr so stdout stays clean for --json and pipes.
            tracing_subscriber::fmt::layer()
                .without_time()
                .with_writer(io::stderr)
                .with_ansi(io::stderr().is_terminal()),
        )
        .init();

    // Handle commands
    let result = match cli.command {
        Commands::Start(args) => start::execute(args).await,
        Commands::Import {
            command: ImportCommand::Procfile(args),
        } => import::execute(args),
        Commands::Stop { selector } => stop::execute(&selector).await,
        Commands::Reap { app, list, .. } => reap::execute(app, list).await,
        Commands::Restart { selector } => restart::execute(&selector).await,
        Commands::Hold {
            app,
            reason,
            duration,
            allow_crash_restarts,
        } => hold::set(&app, reason, duration, allow_crash_restarts).await,
        Commands::Release { app } => hold::release(&app).await,
        Commands::Delete { selector } => delete::execute(&selector).await,
        Commands::Status {
            more,
            daemon,
            lanes,
        } => {
            if daemon {
                status::execute_daemon().await
            } else {
                status::execute(more, lanes).await
            }
        }
        Commands::Policy { command } => match command {
            PolicyCommands::Set {
                selector,
                protected,
                ai_control,
            } => policy::execute_set(&selector, protected, ai_control).await,
        },
        Commands::Show { selector, reveal } => show::execute(&selector, reveal).await,
        Commands::Logs(args) => logs::execute(args).await,
        Commands::Audit(args) => audit::execute(args).map(|status| {
            if !matches!(status, audit::AuditExit::Success) {
                std::process::exit(status as i32);
            }
        }),
        Commands::Approvals { command } => approvals::execute(command).await,
        Commands::Ping => ping::execute().await,
        Commands::Save { force } => save::execute(force).await,
        Commands::Resurrect => resurrect::execute().await,
        Commands::Kill => kill::execute().await,
        Commands::Startup { target } => startup::execute(target, dry_run),
        Commands::Reload { selector } => reload::execute(&selector).await,
        Commands::Scale {
            selector,
            instances,
        } => scale::execute(&selector, instances).await,
        Commands::Flush { selector } => flush::execute(&selector).await,
        Commands::Describe { target } => describe::execute(&target).await,
        Commands::Update { version, force } => update::execute(version, force, dry_run).await,
        Commands::Env(args) => env_cmd::execute(args).await,
        Commands::Top => top::execute().await,
        Commands::Completions { shell } => {
            completions::execute_completions(&shell)?;
            Ok(())
        }
        Commands::ManPage => {
            completions::execute_manpage()?;
            Ok(())
        }
        Commands::Backup { output } => backup::execute_backup(output, dry_run).await,
        Commands::Restore { file, yes } => backup::execute_restore(&file, yes, dry_run).await,
        Commands::Adapter(args) => adapter::execute(args, dry_run).await,
    };

    if let Err(e) = result {
        // a refusal that asks the user for something (a hash to pin, a fingerprint to pass)
        if let Some(refusal) = e.downcast_ref::<adapter::Refusal>() {
            output::print_failure(&refusal.to_string());
            std::process::exit(2);
        }
        output::print_failure(&format!("{:#}", e));
        std::process::exit(1);
    }

    Ok(())
}
