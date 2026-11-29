use anyhow::{bail, Result};
use oxidepm_core::Selector;
use oxidepm_ipc::{Request, Response};

use crate::output::{is_json_mode, sanitize_terminal};

pub async fn execute(app: Option<String>, list: bool) -> Result<()> {
    let selector = app.map_or(Selector::All, |name| {
        name.parse()
            .map_or_else(|_| Selector::ByName(name), Selector::ById)
    });
    let client = super::get_client();
    let response = super::send(&client, &Request::Reap { selector, list }).await?;
    if let Some(done) = super::plan_shown(&response) {
        return done;
    }
    match &response {
        Response::Reaped { method, jobs, .. } => {
            if is_json_mode() {
                println!("{}", serde_json::to_string_pretty(&response)?);
            } else {
                println!("Reaper method: {method}");
                if jobs.is_empty() {
                    println!("No recorded survivors");
                }
                for job in jobs {
                    println!(
                        "{} (id {}, group {}, session {}): PIDs {:?}",
                        sanitize_terminal(&job.name),
                        job.id,
                        job.pgid,
                        job.session,
                        job.pids
                    );
                    if !list {
                        println!("  Still running: {:?}", job.remaining);
                    }
                }
            }
            if !list && jobs.iter().any(|job| !job.remaining.is_empty()) {
                bail!("Some recorded processes are still running");
            }
            Ok(())
        }
        Response::Error { message, .. } => bail!("{message}"),
        _ => bail!("Unexpected response from daemon"),
    }
}
