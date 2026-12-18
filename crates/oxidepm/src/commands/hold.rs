//! Change admission for an existing app.

use anyhow::{bail, Context, Result};
use chrono::{DateTime, TimeDelta, Utc};
use oxidepm_core::Selector;
use oxidepm_ipc::{Request, Response};

use crate::output::print_success;

fn format_hold_expiry(now: DateTime<Utc>, seconds: u64) -> Result<String> {
    i64::try_from(seconds)
        .ok()
        .and_then(TimeDelta::try_seconds)
        .and_then(|delta| now.checked_add_signed(delta))
        .context("hold duration is too large")
        .map(|at| at.to_rfc3339())
}

pub async fn set(
    app: &str,
    reason: String,
    duration: Option<u64>,
    allow_crash_restarts: bool,
) -> Result<()> {
    let now = Utc::now();
    let expires = duration
        .map(|seconds| format_hold_expiry(now, seconds))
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

#[cfg(test)]
mod hold_expiry_tests {
    use super::{format_hold_expiry, DateTime, Utc};

    type Time = DateTime<Utc>;

    fn at(secs: i64, nanos: u32) -> Time {
        DateTime::from_timestamp(secs, nanos).unwrap()
    }

    /// 2026-12-10T12:34:56Z
    const BASE: i64 = 1_796_906_096;

    #[test]
    fn hold_expiry_formats_fixed_instants_with_plus_zero_offset_and_rejects_overflow() {
        for ((secs, nanos), duration, want) in [
            ((BASE, 0), 60, "2026-12-10T12:35:56+00:00"),
            ((BASE, 1_000), 60, "2026-12-10T12:35:56.000001+00:00"),
            ((BASE, 100_000), 60, "2026-12-10T12:35:56.000100+00:00"),
            ((BASE, 120_000_000), 60, "2026-12-10T12:35:56.120+00:00"),
            ((BASE, 123_400_000), 60, "2026-12-10T12:35:56.123400+00:00"),
            (
                (BASE, 123_456_780),
                60,
                "2026-12-10T12:35:56.123456780+00:00",
            ),
            (
                (BASE, 123_456_789),
                60,
                "2026-12-10T12:35:56.123456789+00:00",
            ),
            (
                (BASE, 999_999_999),
                60,
                "2026-12-10T12:35:56.999999999+00:00",
            ),
            ((0, 0), 3600, "1970-01-01T01:00:00+00:00"),
            (
                (4_102_444_799, 500_000_000),
                0,
                "2099-12-31T23:59:59.500+00:00",
            ),
        ] {
            assert_eq!(format_hold_expiry(at(secs, nanos), duration).unwrap(), want);
        }
        let err = format_hold_expiry(at(BASE, 0), u64::MAX).unwrap_err();
        assert_eq!(err.to_string(), "hold duration is too large");
    }
}
