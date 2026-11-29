//! Change admission for an existing app.

use anyhow::{bail, Context, Result};
use chrono::{TimeDelta, Utc};
use oxidepm_core::Selector;
use oxidepm_ipc::{Request, Response};

use crate::output::print_success;

pub async fn set(
    app: &str,
    reason: String,
    duration: Option<u64>,
    allow_crash_restarts: bool,
) -> Result<()> {
    let now = Utc::now();
    let expires = duration
        .map(|seconds| {
            i64::try_from(seconds)
                .ok()
                .and_then(TimeDelta::try_seconds)
                .and_then(|delta| now.checked_add_signed(delta))
                .context("hold duration is too large")
                .map(|at| at.to_rfc3339())
        })
        .transpose()?;
    send(Request::SetHold {
        app: Selector::parse(app),
        reason,
        expires,
        gate_crash_restarts: !allow_crash_restarts,
    })
    .await
}

pub async fn release(app: &str) -> Result<()> {
    send(Request::ClearHold {
        app: Selector::parse(app),
    })
    .await
}

async fn send(request: Request) -> Result<()> {
    let response = super::send(&super::get_client(), &request).await?;
    if let Some(done) = super::plan_shown(&response) {
        return done;
    }
    match response {
        Response::Ok { message } => {
            print_success(&message);
            Ok(())
        }
        Response::Error { code, message } => bail!("{}: {message}", code.as_str()),
        _ => bail!("Unexpected response from daemon"),
    }
}
