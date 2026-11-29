//! The approval inbox records decisions and grants one claim on a matching request.

use std::collections::HashMap;
use std::io::Read;
use std::time::Duration;

use chrono::{DateTime, Utc};
use oxidepm_core::actor::{ActorClass, ActorId, Via};
use oxidepm_core::approval::{
    sanitize_text, valid_id, Approval, ApprovalState, DEFAULT_TTL_SECS, HARD_MAX_TTL_SECS,
};
use oxidepm_core::{Error, Result};
use oxidepm_db::approvals::{ApprovalsRepository, PAGE_SIZE};
use oxidepm_ipc::approval::{ApprovalDecision, DECISION_NOTE_MAX_CHARS};
use oxidepm_ipc::{Request, Response};
use tokio::sync::Mutex;
use tokio::time::Instant;

use crate::adapters::events::EventHub;
use crate::audit::{actor_key, ActorView, ApprovalAudit, Audit, Lanes, Phase, Record};
use crate::policy::ReqCtx;

const BOTH: Lanes = Lanes {
    main: true,
    security: true,
};

#[derive(Clone, Copy)]
struct Deadline {
    wall: DateTime<Utc>,
    monotonic: Instant,
}

impl Deadline {
    fn elapsed(self, wall: DateTime<Utc>, monotonic: Instant) -> bool {
        wall >= self.wall || monotonic >= self.monotonic
    }
}

pub(crate) struct ApprovalInbox {
    repo: ApprovalsRepository,
    // The lock keeps the database, deadlines and event order together.
    deadlines: Mutex<HashMap<String, Deadline>>,
    max_ttl_secs: u64,
}

impl ApprovalInbox {
    pub(crate) fn new(repo: ApprovalsRepository) -> Self {
        Self {
            repo,
            deadlines: Mutex::new(HashMap::new()),
            max_ttl_secs: HARD_MAX_TTL_SECS,
        }
    }

    pub(crate) async fn load(
        &mut self,
        max_ttl_secs: u64,
        audit: &Audit,
        events: Option<&EventHub>,
    ) -> Result<()> {
        self.max_ttl_secs = max_ttl_secs;
        let active = self.repo.active().await?;
        let (wall, monotonic) = (Utc::now(), Instant::now());
        let mut deadlines = self.deadlines.lock().await;
        for row in active {
            let remaining = (row.expires_at - wall).to_std().unwrap_or_default();
            deadlines.insert(
                row.id,
                Deadline {
                    wall: row.expires_at,
                    monotonic: monotonic + remaining.min(Duration::from_secs(HARD_MAX_TTL_SECS)),
                },
            );
        }
        self.expire_due(&mut deadlines, audit, events).await
    }

    pub(crate) async fn expire(&self, audit: &Audit, events: Option<&EventHub>) -> Result<()> {
        let mut deadlines = self.deadlines.lock().await;
        self.expire_due(&mut deadlines, audit, events).await
    }

    async fn expire_due(
        &self,
        deadlines: &mut HashMap<String, Deadline>,
        audit: &Audit,
        events: Option<&EventHub>,
    ) -> Result<()> {
        let (wall, monotonic) = (Utc::now(), Instant::now());
        let due: Vec<_> = deadlines
            .iter()
            .filter(|(_, deadline)| deadline.elapsed(wall, monotonic))
            .map(|(id, _)| id.clone())
            .collect();
        for id in due {
            if let Some(mut row) = self.repo.get(&id).await? {
                let previous = row.state;
                if matches!(previous, ApprovalState::Pending | ApprovalState::Approved) {
                    row.state = ApprovalState::Expired;
                    self.repo.transition(&row, previous, || true).await?;
                    publish(audit, events, None, "approval.expire", &row);
                }
            }
            deadlines.remove(&id);
        }
        Ok(())
    }

    pub(crate) async fn handle(
        &self,
        ctx: &ReqCtx,
        request: Request,
        audit: &Audit,
        events: Option<&EventHub>,
    ) -> Result<Response> {
        let mut deadlines = self.deadlines.lock().await;
        self.expire_due(&mut deadlines, audit, events).await?;
        let actor = &ctx.actor;
        let wire = actor.wire();
        let op = request.name();
        let row = match request {
            Request::ApprovalRequest(input) => {
                let subject = sanitize_text(&input.subject);
                if subject.trim().is_empty() || subject.trim() == "*" {
                    return Err(Error::InvalidSpec(
                        "approval subject must name one action".into(),
                    ));
                }
                let ttl = input
                    .ttl_secs
                    .unwrap_or(DEFAULT_TTL_SECS.min(self.max_ttl_secs));
                if !(1..=self.max_ttl_secs).contains(&ttl) {
                    return Err(Error::InvalidSpec(format!(
                        "approval ttl_secs must be between 1 and {}",
                        self.max_ttl_secs
                    )));
                }
                let mut random = [0u8; 16];
                std::fs::File::open("/dev/urandom")?.read_exact(&mut random)?;
                let id = format!("apr_{:032x}", u128::from_be_bytes(random));
                let (wall, monotonic) = (Utc::now(), Instant::now());
                let row = Approval {
                    id,
                    requester: wire,
                    requester_via: actor.via.as_str().into(),
                    kind: input.kind,
                    subject,
                    subject_sha256: input.subject_sha256,
                    purpose: sanitize_text(&input.purpose),
                    state: ApprovalState::Pending,
                    created_at: wall,
                    expires_at: wall + chrono::TimeDelta::seconds(ttl as i64),
                    decider: None,
                    decided_at: None,
                    decision_note: None,
                    consumed_at: None,
                };
                if let Err(error) = self.repo.create(&row, &actor_key(actor)).await {
                    if matches!(error, Error::RateLimited(_)) {
                        audit.approval_rate_limited(actor, &actor_view(ctx));
                    }
                    return Err(error);
                }
                deadlines.insert(
                    row.id.clone(),
                    Deadline {
                        wall: row.expires_at,
                        monotonic: monotonic + Duration::from_secs(ttl),
                    },
                );
                row
            }
            Request::ApprovalList { state, offset } => {
                let owner = (!is_human(actor)).then_some((wire.as_str(), requester_via(actor)));
                let mut approvals = self.repo.list(owner, state, offset).await?;
                let next_offset = if approvals.len() > PAGE_SIZE as usize {
                    approvals.pop();
                    offset.checked_add(PAGE_SIZE)
                } else {
                    None
                };
                return Ok(Response::Approvals {
                    approvals,
                    next_offset,
                });
            }
            Request::ApprovalShow { id } => {
                let approval = self.find(ctx, &id, is_human(actor)).await?;
                return Ok(Response::Approval { approval });
            }
            Request::ApprovalCancel { id } => {
                let mut row = self.find(ctx, &id, is_human(actor)).await?;
                require_state(&row, ApprovalState::Pending)?;
                row.state = ApprovalState::Cancelled;
                self.transition(&row, ApprovalState::Pending, &mut deadlines, audit, events)
                    .await?;
                row
            }
            Request::ApprovalDecide {
                id,
                decision,
                decision_note,
            } => {
                let mut row = self.find(ctx, &id, true).await?;
                require_state(&row, ApprovalState::Pending)?;
                if decision_note
                    .as_ref()
                    .is_some_and(|note| note.chars().nth(DECISION_NOTE_MAX_CHARS).is_some())
                {
                    return Err(Error::InvalidSpec(
                        "approval decision note exceeds 256 characters".into(),
                    ));
                }
                row.state = match decision {
                    ApprovalDecision::Approve => ApprovalState::Approved,
                    ApprovalDecision::Deny => ApprovalState::Denied,
                };
                row.decider = Some(wire);
                row.decision_note = decision_note.map(|note| sanitize_text(&note));
                ack(audit, ctx, op, &row).await?;
                row.decided_at = Some(Utc::now());
                self.transition(&row, ApprovalState::Pending, &mut deadlines, audit, events)
                    .await?;
                row
            }
            Request::ApprovalConsume(binding) => {
                let mut row = self.find(ctx, &binding.id, false).await?;
                require_state(&row, ApprovalState::Approved)?;
                if row.kind != binding.kind
                    || row.subject != binding.subject
                    || row.subject_sha256 != binding.subject_sha256
                {
                    return Err(Error::ApprovalConflict(
                        "the action does not match the approval".into(),
                    ));
                }
                row.state = ApprovalState::Consumed;
                ack(audit, ctx, op, &row).await?;
                row.consumed_at = Some(Utc::now());
                self.transition(&row, ApprovalState::Approved, &mut deadlines, audit, events)
                    .await?;
                row
            }
            _ => return Err(Error::Internal("expected an approval request".into())),
        };
        publish(audit, events, Some(ctx), op, &row);
        Ok(Response::Approval { approval: row })
    }

    async fn find(&self, ctx: &ReqCtx, id: &str, any_owner: bool) -> Result<Approval> {
        if !valid_id(id) {
            return Err(Error::ApprovalNotFound);
        }
        let actor = &ctx.actor;
        self.repo
            .get(id)
            .await?
            .filter(|row| {
                any_owner
                    || (row.requester == actor.wire()
                        && requester_via(actor).is_none_or(|via| row.requester_via == via))
            })
            .ok_or(Error::ApprovalNotFound)
    }

    async fn transition(
        &self,
        row: &Approval,
        previous: ApprovalState,
        deadlines: &mut HashMap<String, Deadline>,
        audit: &Audit,
        events: Option<&EventHub>,
    ) -> Result<()> {
        let deadline = deadlines
            .get(&row.id)
            .copied()
            .ok_or_else(|| Error::Internal("missing approval deadline".into()))?;
        let result = self
            .repo
            .transition(row, previous, || {
                !deadline.elapsed(Utc::now(), Instant::now())
            })
            .await;
        if matches!(result, Err(Error::ApprovalExpired)) {
            self.expire_due(deadlines, audit, events).await?;
        }
        result?;
        if row.state != ApprovalState::Approved {
            deadlines.remove(&row.id);
        }
        Ok(())
    }
}

fn is_human(actor: &ActorId) -> bool {
    actor.class == ActorClass::Human && actor.via == Via::Main
}

fn requester_via(actor: &ActorId) -> Option<&'static str> {
    // A daemon-attributed adapter has the same identity on its service and session channels.
    (actor.class != ActorClass::Adapter).then_some(actor.via.as_str())
}

fn require_state(row: &Approval, expected: ApprovalState) -> Result<()> {
    if row.state == expected {
        Ok(())
    } else if row.state == ApprovalState::Expired {
        Err(Error::ApprovalExpired)
    } else {
        Err(Error::ApprovalConflict(format!(
            "the approval is {}, expected {}",
            row.state.as_str(),
            expected.as_str()
        )))
    }
}

fn actor_view(ctx: &ReqCtx) -> ActorView {
    ActorView::of(&ctx.actor, ctx.peer.pid, ctx.peer.uid)
}

fn record(ctx: Option<&ReqCtx>, op: &str, row: &Approval, phase: Phase) -> Record {
    let mut record = Record::new(phase);
    record.op = Some(op.into());
    record.actor = Some(ctx.map_or_else(
        || ActorView::of(&ActorId::system("approvals"), None, None),
        actor_view,
    ));
    record.approval = Some(ApprovalAudit::stored(row));
    record
}

async fn ack(audit: &Audit, ctx: &ReqCtx, op: &str, row: &Approval) -> Result<()> {
    // Acknowledged intent precedes the state change. The outcome is written after commit.
    let mut decision = record(Some(ctx), op, row, Phase::Decision);
    decision.decision = Some("allow".into());
    audit.decision(decision, BOTH, true).await
}

fn publish(
    audit: &Audit,
    events: Option<&EventHub>,
    ctx: Option<&ReqCtx>,
    op: &str,
    row: &Approval,
) {
    audit.queue(record(ctx, op, row, Phase::Approval), BOTH);
    if let Some(events) = events {
        events.publish_approval(row);
    }
}
