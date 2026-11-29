//! Restart command implementation

use anyhow::{bail, Result};
use oxidepm_core::{ErrorCode, Selector};
use oxidepm_ipc::{ItemOutcome, Request, Response};

use crate::output::{print_error, print_success};

pub async fn execute(selector: &str) -> Result<()> {
    let client = super::get_client();
    let selector = Selector::parse(selector);

    let response = super::send(&client, &Request::Restart { selector }).await?;

    if let Some(done) = super::plan_shown(&response) {
        return done;
    }

    match response {
        Response::Restarted { count, items } => {
            for item in items {
                if let ItemOutcome::Err {
                    code: ErrorCode::Busy,
                    message,
                } = item.result
                {
                    bail!("{}: {message}", ErrorCode::Busy.as_str());
                }
            }
            if count > 0 {
                print_success(&format!("Restarted {} process(es)", count));
            } else {
                print_success("No processes to restart");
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
