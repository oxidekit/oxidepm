//! Reload command implementation.

use anyhow::{bail, Result};
use oxidepm_core::Selector;
use oxidepm_ipc::client::{FAST_TIMEOUT, SLOW_TIMEOUT};
use oxidepm_ipc::{ItemOutcome, Request, Response};
use std::time::Duration;

use crate::output::{print_success, sanitize_terminal};

pub async fn execute(selector: &str) -> Result<()> {
    // The daemon has a deadline for each phase. A batch can outlast the normal IPC deadline.
    let timeout = if super::is_dry_run() {
        SLOW_TIMEOUT
    } else {
        Duration::MAX
    };
    let client = super::get_client().with_timeouts(FAST_TIMEOUT, timeout);
    let response = super::send(
        &client,
        &Request::Reload {
            selector: Selector::parse(selector),
        },
    )
    .await?;
    if let Some(done) = super::plan_shown(&response) {
        return done;
    }

    match response {
        Response::Reloaded { count, items, kind } => {
            let mut errors = Vec::new();
            for item in items {
                match item.result {
                    ItemOutcome::Ok {
                        detail: Some(warning),
                        ..
                    } => {
                        println!("{}", sanitize_terminal(&warning));
                    }
                    ItemOutcome::Err { code, message } => {
                        errors.push(format!(
                            "{}: {}",
                            code.as_str(),
                            sanitize_terminal(&message)
                        ));
                    }
                    ItemOutcome::Ok { .. } => {}
                }
            }
            if !errors.is_empty() {
                bail!("{}", errors.join("\n"));
            }
            if count == 0 {
                print_success("No processes to reload");
            } else {
                print_success(&format!(
                    "Reloaded {count} process(es) ({})",
                    sanitize_terminal(&kind)
                ));
            }
            Ok(())
        }
        Response::Error { message, .. } => bail!("{}", sanitize_terminal(&message)),
        _ => bail!("Unexpected response from daemon"),
    }
}
