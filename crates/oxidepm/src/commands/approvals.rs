//! Review requests and confirm approval decisions at a terminal.

use std::io::{self, IsTerminal, Write};

use anyhow::{bail, Result};
use chrono::{DateTime, SecondsFormat, Utc};
use oxidepm_core::approval::{sanitize_text, Approval, ApprovalState};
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
        for row in rows {
            println!(
                "{}  {}  {}  {}",
                row.id,
                row.state.as_str(),
                row.kind,
                row.subject
            );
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
    Ok(())
}
