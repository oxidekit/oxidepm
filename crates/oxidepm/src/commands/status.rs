//! Status command implementation

use anyhow::{bail, Result};
use oxidepm_ipc::{Request, Response};

use crate::output::{
    is_json_mode, print_error, print_status_snapshot, print_status_table,
    print_status_table_extended, status_notes,
};
use crate::style::{self, Role};

pub async fn execute(show_more: bool, lanes: bool) -> Result<()> {
    let client = super::get_client();
    let snapshot = !show_more && (is_json_mode() || lanes);
    let request = if snapshot {
        Request::StatusSnapshot
    } else {
        Request::Status
    };

    let response = super::send(&client, &request).await?;

    match (snapshot, response) {
        (true, Response::StatusSnapshot { apps }) => print_status_snapshot(&apps, lanes),
        (false, Response::Status { apps }) => {
            if show_more {
                print_status_table_extended(&apps);
            } else {
                print_status_table(&apps);
            }
            // Holds and waits are only in the status snapshot. A daemon that does not answer it
            // (an older one, or a socket that refuses it) just gets the table.
            if !is_json_mode() && !apps.is_empty() {
                if let Ok(Response::StatusSnapshot { apps }) =
                    super::send(&client, &Request::StatusSnapshot).await
                {
                    for note in status_notes(&crate::style::out(), &apps) {
                        println!("{note}");
                    }
                }
            }
            Ok(())
        }
        (_, Response::Error { message, .. }) => {
            print_error(&message);
            bail!(message)
        }
        _ => {
            print_error("Unexpected response from daemon");
            bail!("Unexpected response")
        }
    }
}

/// `oxidepm status --daemon`: how the daemon itself is.
pub async fn execute_daemon() -> Result<()> {
    let client = super::get_client();

    let response = super::send(&client, &Request::DaemonStatus).await?;

    match response {
        Response::DaemonStatus {
            audit,
            audit_lost,
            agent_socket,
            adapters,
            warnings,
            sandbox,
        } => {
            if is_json_mode() {
                let json = serde_json::json!({
                    "audit": audit,
                    "audit_lost": audit_lost,
                    "agent_socket": agent_socket,
                    "adapters": adapters,
                    "warnings": warnings,
                    "sandbox": sandbox,
                });
                println!("{}", serde_json::to_string_pretty(&json)?);
                return Ok(());
            }
            // the same words for pipes and terminals; a terminal also gets them weighted
            let theme = style::out();
            let label = |text: &str| theme.paint(Role::Dim, text);
            let fine = |good: bool| if good { Role::Ok } else { Role::Warn };
            println!(
                "{}    {}",
                label("audit log:"),
                theme.paint(fine(audit == "ok"), &audit)
            );
            if audit_lost > 0 {
                println!(
                    "{} {}",
                    label("audit lines lost:"),
                    theme.paint(Role::Warn, &audit_lost.to_string())
                );
            }
            println!(
                "{} {}",
                label("agent socket:"),
                theme.paint(
                    fine(agent_socket),
                    if agent_socket { "bound" } else { "not bound" }
                )
            );
            if let Some(sandbox) = &sandbox {
                let launcher = if sandbox.launcher {
                    "launcher installed"
                } else {
                    "launcher NOT installed"
                };
                println!(
                    "{}      {} ({})",
                    label("sandbox:"),
                    sandbox.summary,
                    theme.paint(fine(sandbox.launcher), launcher)
                );
            }
            for adapter in &adapters {
                match &adapter.note {
                    Some(note) => println!(
                        "{} {} ({})",
                        label(&format!("adapter {}:", adapter.name)),
                        adapter.state,
                        note
                    ),
                    None => println!(
                        "{} {}",
                        label(&format!("adapter {}:", adapter.name)),
                        adapter.state
                    ),
                }
            }
            for warning in &warnings {
                println!("{} {warning}", theme.paint(Role::Warn, "warning:"));
            }
            Ok(())
        }
        Response::Error { message, .. } => {
            print_error(&message);
            bail!(message)
        }
        _ => {
            print_error("Unexpected response from daemon");
            bail!("Unexpected response")
        }
    }
}
