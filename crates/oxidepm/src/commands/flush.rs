//! Flush command implementation - clears/truncates log files

use anyhow::{bail, Result};
use oxidepm_core::Selector;
use oxidepm_ipc::{Request, Response};

use crate::output::{print_error, print_success, sanitize_terminal};

pub async fn execute(selector: &str) -> Result<()> {
    let client = super::get_client();
    let selector = Selector::parse(selector);

    let response = super::send(&client, &Request::Flush { selector }).await?;

    if let Some(done) = super::plan_shown(&response) {
        return done;
    }

    match response {
        Response::Flushed { count, items } => {
            let errors = super::item_errors(&items);
            if count > 0 {
                print_success(&format!("Flushed logs for {} process(es)", count));
            } else if errors.is_empty() {
                print_error("No matching processes found");
            }
            if !errors.is_empty() {
                bail!("{}", errors.join("\n"));
            }
            Ok(())
        }
        Response::Error { message, .. } => {
            let clean = sanitize_terminal(&message);
            print_error(&clean);
            bail!(clean)
        }
        _ => {
            print_error("Unexpected response from daemon");
            bail!("Unexpected response")
        }
    }
}
