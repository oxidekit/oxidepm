//! Review requests and confirm approval decisions at a terminal.

use std::io::{self, IsTerminal, Write};

use anyhow::{bail, Result};
use chrono::{DateTime, SecondsFormat, Utc};
use oxidepm_core::approval::{payload_digest, sanitize_text, Approval, ApprovalState};
use oxidepm_ipc::approval::ApprovalDecision;
use oxidepm_ipc::{IpcClient, Request, Response};

use crate::cli::{ApprovalCommands, ApprovalDecisionArgs};
use crate::output::is_json_mode;

pub async fn execute(command: ApprovalCommands) -> Result<()> {
    let client = super::get_client();
    match command {
        ApprovalCommands::List => list(&client).await,
        ApprovalCommands::Show { id } => {
            let approval = show(&client, &id).await?;
            print_approval(&approval)
        }
        ApprovalCommands::Approve(args) => decide(&client, args, ApprovalDecision::Approve).await,
        ApprovalCommands::Deny(args) => decide(&client, args, ApprovalDecision::Deny).await,
    }
}

async fn list(client: &IpcClient) -> Result<()> {
    let mut rows = Vec::new();
    let mut offset = 0;
    loop {
        let request = Request::ApprovalList {
            state: None,
            offset,
            handled_by_me: false,
        };
        match super::send(client, &request).await? {
            Response::Approvals {
                approvals,
                next_offset,
            } => {
                rows.extend(approvals.into_iter().map(sanitize_approval));
                match next_offset {
                    Some(next) if next > offset => offset = next,
                    Some(_) => bail!("The daemon returned an invalid approval page offset"),
                    None => break,
                }
            }
            Response::Error { code, message, .. } => bail!("{code}: {}", sanitize_text(&message)),
            _ => bail!("Unexpected response from daemon"),
        }
    }
    if is_json_mode() {
        println!("{}", serde_json::to_string_pretty(&rows)?);
    } else if rows.is_empty() {
        println!("No approval requests");
    } else {
        let show_handler = rows.iter().any(|row| row.handler.is_some());
        for row in rows {
            if show_handler {
                println!(
                    "{}  {}  {}  {}  {}",
                    row.id,
                    row.state.as_str(),
                    row.kind,
                    row.handler.as_deref().unwrap_or("-"),
                    row.subject
                );
            } else {
                println!(
                    "{}  {}  {}  {}",
                    row.id,
                    row.state.as_str(),
                    row.kind,
                    row.subject
                );
            }
        }
    }
    Ok(())
}

async fn show(client: &IpcClient, id: &str) -> Result<Approval> {
    let request = Request::ApprovalShow { id: id.to_owned() };
    approval_response(super::send(client, &request).await?, id)
}

async fn decide(
    client: &IpcClient,
    args: ApprovalDecisionArgs,
    decision: ApprovalDecision,
) -> Result<()> {
    if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
        bail!("Approval decisions require a terminal for both input and output");
    }
    let approval = show(client, &args.id).await?;
    if approval.state != ApprovalState::Pending {
        bail!("Approval request is {}", approval.state.as_str());
    }
    let word = match decision {
        ApprovalDecision::Approve => "approve",
        ApprovalDecision::Deny => "deny",
    };
    {
        let mut out = io::stdout().lock();
        write_approval(&mut out, &approval)?;
        write!(out, "\nType '{word}' to confirm: ")?;
        out.flush()?;
    }
    let mut confirmation = String::new();
    io::stdin().read_line(&mut confirmation)?;
    if confirmation.trim() != word {
        bail!("Approval decision cancelled");
    }
    let request = Request::ApprovalDecide {
        id: args.id.clone(),
        decision,
        decision_note: args.reason,
    };
    let result = approval_response(super::send(client, &request).await?, &args.id)?;
    if is_json_mode() {
        println!("{}", serde_json::to_string_pretty(&result)?);
    } else {
        println!("{} {}", result.id, result.state.as_str());
    }
    Ok(())
}

fn approval_response(response: Response, id: &str) -> Result<Approval> {
    match response {
        Response::Approval { approval } if approval.id == id => Ok(sanitize_approval(approval)),
        Response::Error { code, message, .. } => bail!("{code}: {}", sanitize_text(&message)),
        _ => bail!("Unexpected response from daemon"),
    }
}

fn sanitize_approval(mut approval: Approval) -> Approval {
    approval.id = sanitize_text(&approval.id);
    approval.kind = sanitize_text(&approval.kind);
    approval.subject = sanitize_text(&approval.subject);
    approval.subject_sha256 = approval.subject_sha256.as_deref().map(sanitize_text);
    approval.purpose = sanitize_text(&approval.purpose);
    approval.requester = sanitize_text(&approval.requester);
    approval.requester_via = sanitize_text(&approval.requester_via);
    approval.decider = approval.decider.as_deref().map(sanitize_text);
    approval.decision_note = approval.decision_note.as_deref().map(sanitize_text);
    approval.handler = approval.handler.as_deref().map(sanitize_text);
    approval.payload = approval.payload.as_deref().map(sanitize_text);
    approval
}

fn print_approval(approval: &Approval) -> Result<()> {
    if is_json_mode() {
        println!("{}", serde_json::to_string_pretty(approval)?);
    } else {
        write_approval(&mut io::stdout().lock(), approval)?;
    }
    Ok(())
}

fn timestamp(time: DateTime<Utc>) -> String {
    time.to_rfc3339_opts(SecondsFormat::AutoSi, true)
}

fn write_approval(out: &mut impl Write, row: &Approval) -> io::Result<()> {
    writeln!(out, "Approval:    {}", row.id)?;
    writeln!(out, "State:       {}", row.state.as_str())?;
    writeln!(
        out,
        "Requester:   {} (via {})",
        row.requester, row.requester_via
    )?;
    writeln!(out, "Kind:        {}", row.kind)?;
    writeln!(out, "Subject:     {}", row.subject)?;
    writeln!(
        out,
        "SHA-256:     {}",
        row.subject_sha256.as_deref().unwrap_or("(none)")
    )?;
    writeln!(out, "Purpose:     {}", row.purpose)?;
    if let Some(handler) = &row.handler {
        writeln!(out, "Handler:     {handler}")?;
    }
    writeln!(out, "Created:     {}", timestamp(row.created_at))?;
    writeln!(out, "Expires:     {}", timestamp(row.expires_at))?;
    if let Some(decider) = &row.decider {
        writeln!(out, "Decider:     {decider}")?;
    }
    if let Some(time) = row.decided_at {
        writeln!(out, "Decided:     {}", timestamp(time))?;
    }
    if let Some(note) = &row.decision_note {
        writeln!(out, "Reason:      {note}")?;
    }
    if let Some(time) = row.consumed_at {
        writeln!(out, "Consumed:    {}", timestamp(time))?;
    }
    if let Some(payload) = &row.payload {
        write_payload(out, payload)?;
    }
    Ok(())
}

/// The payload as a quoted block, so a person sees the text they approve.
fn write_payload(out: &mut impl Write, payload: &str) -> io::Result<()> {
    const WIDTH: usize = 96;
    let text = sanitize_text(payload);
    let digest = payload_digest(payload);
    writeln!(
        out,
        "Payload ({} characters, sha256 {}):",
        text.chars().count(),
        &digest[..12]
    )?;
    let chars: Vec<char> = text.chars().collect();
    if chars.is_empty() {
        writeln!(out, "> ")?;
    }
    for line in chars.chunks(WIDTH) {
        writeln!(out, "> {}", line.iter().collect::<String>())?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(secs: i64, nanos: u32) -> DateTime<Utc> {
        DateTime::from_timestamp(secs, nanos).unwrap()
    }

    fn shown(row: &Approval) -> String {
        let mut out = Vec::new();
        write_approval(&mut out, row).unwrap();
        String::from_utf8(out).unwrap()
    }

    #[test]
    fn approval_times_are_shown_with_z_and_the_shortest_si_fraction() {
        let base = 1_796_906_096; // 2026-12-10T12:34:56Z
        let row = Approval {
            id: format!("apr_{:032x}", 1),
            requester: "ai:publisher".into(),
            requester_via: "agent".into(),
            kind: "repo.publish".into(),
            subject: "release-notes".into(),
            subject_sha256: None,
            purpose: "Publish".into(),
            state: ApprovalState::Consumed,
            created_at: at(base, 0),
            expires_at: at(base, 120_000_000),
            decider: Some("human:operator".into()),
            decided_at: Some(at(base, 123_400_000)),
            decision_note: None,
            consumed_at: Some(at(base, 123_456_789)),
            handler: None,
            payload: None,
        };
        let text = shown(&row);
        for line in [
            "Created:     2026-12-10T12:34:56Z\n",
            "Expires:     2026-12-10T12:34:56.120Z\n",
            "Decided:     2026-12-10T12:34:56.123400Z\n",
            "Consumed:    2026-12-10T12:34:56.123456789Z\n",
        ] {
            assert!(text.contains(line), "{line:?} in {text}");
        }
        let mut pending = row;
        pending.decided_at = None;
        pending.consumed_at = None;
        pending.created_at = at(base, 1_000);
        pending.expires_at = at(base, 100_000);
        let text = shown(&pending);
        assert!(
            text.contains("Created:     2026-12-10T12:34:56.000001Z\n"),
            "{text}"
        );
        assert!(
            text.contains("Expires:     2026-12-10T12:34:56.000100Z\n"),
            "{text}"
        );
        assert!(
            !text.contains("Decided:") && !text.contains("Consumed:"),
            "{text}"
        );
    }
}
