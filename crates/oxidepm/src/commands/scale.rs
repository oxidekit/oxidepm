//! Scale command implementation.

use anyhow::{bail, Result};
use oxidepm_core::Selector;
use oxidepm_ipc::client::{FAST_TIMEOUT, SLOW_TIMEOUT};
use oxidepm_ipc::{ItemOutcome, Request, Response};
use std::time::Duration;

use crate::output::{is_json_mode, print_success, sanitize_terminal};

pub async fn execute(selector: &str, instances: u32) -> Result<()> {
    let timeout = if super::is_dry_run() {
        SLOW_TIMEOUT
    } else {
        Duration::MAX
    };
    let client = super::get_client().with_timeouts(FAST_TIMEOUT, timeout);
    let response = super::send(
        &client,
        &Request::Scale {
            selector: Selector::parse(selector),
            instances,
        },
    )
    .await?;
    if let Some(done) = super::plan_shown(&response) {
        return done;
    }

    match response {
        Response::Scaled {
            count,
            items,
            from,
            to,
        } => {
            if is_json_mode() {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&Response::Scaled {
                        count,
                        items: items.clone(),
                        from,
                        to,
                    })?
                );
            }
            let mut errors = Vec::new();
            let mut single_ok: Option<(String, Option<String>)> = None;
            for item in &items {
                match &item.result {
                    ItemOutcome::Ok { detail, .. } => {
                        if items.len() == 1 {
                            single_ok = Some((item.name.clone(), detail.clone()));
                        }
                    }
                    ItemOutcome::Err { code, message } => {
                        errors.push(format!("{}: {}", code.as_str(), sanitize_terminal(message)));
                    }
                }
            }
            if !errors.is_empty() {
                bail!("{}", errors.join("\n"));
            }
            if !is_json_mode() {
                if let Some((name, detail)) = single_ok {
                    let clean_name = sanitize_terminal(&name);
                    if from == to {
                        print_success(&format!(
                            "Cluster {clean_name} already has {to} instance(s)"
                        ));
                    } else if to < from {
                        if let Some(detail) = detail {
                            print_success(&format!(
                                "Scaled {clean_name} from {from} to {to} instances ({})",
                                sanitize_terminal(&detail)
                            ));
                        } else {
                            print_success(&format!(
                                "Scaled {clean_name} from {from} to {to} instances"
                            ));
                        }
                    } else {
                        print_success(&format!(
                            "Scaled {clean_name} from {from} to {to} instances"
                        ));
                    }
                } else if count == 0 {
                    print_success("No clusters changed");
                } else {
                    print_success(&format!("Scaled {count} cluster(s)"));
                }
            }
            Ok(())
        }
        Response::Error { message, .. } => bail!("{}", sanitize_terminal(&message)),
        _ => bail!("Unexpected response from daemon"),
    }
}
