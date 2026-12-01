//! The approval inbox records decisions and grants one claim on a matching request.

use std::collections::HashMap;
use std::io::Read;
use std::time::Duration;

use chrono::{DateTime, Utc};
use oxidepm_core::actor::{ActorClass, ActorId, Via};
use oxidepm_core::approval::{
    payload_digest, sanitize_text, valid_id, Approval, ApprovalState, DEFAULT_TTL_SECS,
    HARD_MAX_TTL_SECS,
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
    // Closing drains the current operation and takes the index out of service.
    deadlines: Mutex<Option<HashMap<String, Deadline>>>,
    max_ttl_secs: u64,
}

impl ApprovalInbox {
    pub(crate) fn new(repo: ApprovalsRepository) -> Self {
        Self {
            repo,
            deadlines: Mutex::new(Some(HashMap::new())),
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
        let mut deadlines = HashMap::new();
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
        self.expire_due(&mut deadlines, audit, events).await?;
        *self.deadlines.get_mut() = Some(deadlines);
        Ok(())
    }

    pub(crate) async fn expire(&self, audit: &Audit, events: Option<&EventHub>) -> Result<()> {
        if let Some(deadlines) = self.deadlines.lock().await.as_mut() {
            self.expire_due(deadlines, audit, events).await?;
        }
        Ok(())
    }

    pub(crate) async fn close(&self) {
        *self.deadlines.lock().await = None;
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
        let mut guard = self.deadlines.lock().await;
        let deadlines = guard.as_mut().ok_or(Error::ShuttingDown)?;
        self.expire_due(deadlines, audit, events).await?;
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
                let handler = input.handler;
                if handler.is_some() && actor.class == ActorClass::Adapter {
                    return Err(Error::PolicyDenied(
                        "adapters cannot address approval requests to other adapters".into(),
                    ));
                }
                let payload = input.payload.map(|text| sanitize_text(&text));
                let mut subject_sha256 = input.subject_sha256;
                if let Some(payload) = &payload {
                    let digest = payload_digest(payload);
                    match &subject_sha256 {
                        Some(given) if *given != digest => {
                            return Err(Error::InvalidSpec(
                                "subject_sha256 does not match the payload".into(),
                            ))
                        }
                        _ => subject_sha256 = Some(digest),
                    }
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
                    subject_sha256,
                    purpose: sanitize_text(&input.purpose),
                    state: ApprovalState::Pending,
                    created_at: wall,
                    expires_at: wall + chrono::TimeDelta::seconds(ttl as i64),
                    decider: None,
                    decided_at: None,
                    decision_note: None,
                    consumed_at: None,
                    handler,
                    payload,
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
            Request::ApprovalList {
                state,
                offset,
                handled_by_me,
            } => {
                let mut approvals = if handled_by_me {
                    if actor.class != ActorClass::Adapter {
                        return Err(Error::InvalidSpec(
                            "handled_by_me is only for adapters".into(),
                        ));
                    }
                    self.repo.list_handled(&actor.label, state, offset).await?
                } else {
                    let owner = (!is_human(actor)).then_some((wire.as_str(), requester_via(actor)));
                    self.repo.list(owner, state, offset).await?
                };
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
                let approval = match self.find(ctx, &id, is_human(actor)).await {
                    Err(Error::ApprovalNotFound) => self.find_handled(ctx, &id).await?,
                    other => other?,
                };
                return Ok(Response::Approval { approval });
            }
            Request::ApprovalCancel { id } => {
                let mut row = self.find(ctx, &id, is_human(actor)).await?;
                require_state(&row, ApprovalState::Pending)?;
                row.state = ApprovalState::Cancelled;
                self.transition(&row, ApprovalState::Pending, deadlines, audit, events)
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
                self.transition(&row, ApprovalState::Pending, deadlines, audit, events)
                    .await?;
                row
            }
            Request::ApprovalConsume(binding) => {
                // A request with a handler is claimed by that adapter alone, else by its requester.
                let mut row = match self.find_handled(ctx, &binding.id).await {
                    Ok(row) => row,
                    Err(Error::ApprovalNotFound) => {
                        let row = self.find(ctx, &binding.id, false).await?;
                        if row.handler.is_some() {
                            return Err(Error::ApprovalNotFound);
                        }
                        row
                    }
                    Err(other) => return Err(other),
                };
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
                self.transition(&row, ApprovalState::Approved, deadlines, audit, events)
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

    /// A row addressed to the calling adapter.
    async fn find_handled(&self, ctx: &ReqCtx, id: &str) -> Result<Approval> {
        let actor = &ctx.actor;
        if !valid_id(id) || actor.class != ActorClass::Adapter {
            return Err(Error::ApprovalNotFound);
        }
        self.repo
            .get(id)
            .await?
            .filter(|row| row.handler.as_deref() == Some(&*actor.label))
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audit::AuditConfig;
    use crate::policy::{PeerCred, PeerLabel};
    use oxidepm_core::{ErrorCode, Paths};
    use oxidepm_db::Database;
    use oxidepm_ipc::approval::{ApprovalBinding, ApprovalInput};
    use oxidepm_ipc::Envelope;
    use tempfile::TempDir;

    struct Rig {
        _tmp: TempDir,
        paths: Paths,
        inbox: ApprovalInbox,
        audit: Audit,
    }

    impl Rig {
        async fn new() -> Self {
            let tmp = TempDir::new().unwrap();
            let paths = Paths::new(tmp.path().join("home"));
            let db = Database::new(&paths.db()).await.unwrap();
            let audit = Audit::new(&paths);
            Self {
                _tmp: tmp,
                paths,
                inbox: ApprovalInbox::new(db.approvals()),
                audit,
            }
        }

        async fn call(&self, ctx: &ReqCtx, request: Request) -> Result<Approval> {
            match self.inbox.handle(ctx, request, &self.audit, None).await? {
                Response::Approval { approval } => Ok(approval),
                other => panic!("unexpected reply: {other:?}"),
            }
        }
    }

    fn ctx(via: Via, claim: Option<&str>) -> ReqCtx {
        let mut envelope = Envelope::new("test", Request::Ping);
        envelope.actor = claim.map(str::to_string);
        ReqCtx::new(PeerCred::default(), via, &envelope)
    }

    fn create() -> Request {
        Request::ApprovalRequest(ApprovalInput {
            kind: "repo.publish".into(),
            subject: "release-notes".into(),
            subject_sha256: Some("a".repeat(64)),
            purpose: "Publish the release notes".into(),
            ttl_secs: None,
            handler: None,
            payload: None,
        })
    }

    fn decide(approval: &Approval) -> Request {
        Request::ApprovalDecide {
            id: approval.id.clone(),
            decision: ApprovalDecision::Approve,
            decision_note: Some("Looks\n good\u{202e}".into()),
        }
    }

    fn binding(approval: &Approval) -> ApprovalBinding {
        ApprovalBinding {
            id: approval.id.clone(),
            kind: approval.kind.clone(),
            subject: approval.subject.clone(),
            subject_sha256: approval.subject_sha256.clone(),
        }
    }

    #[tokio::test]
    async fn an_attributed_adapter_cannot_decide_on_the_main_socket() {
        use oxidepm_adapter_proto::{HostLevel, HostScope};

        let mut envelope = Envelope::new("test", Request::Ping);
        envelope.actor = Some("human:operator".into());
        let label = PeerLabel::Adapter {
            name: "publisher".into(),
            grant: crate::policy::AdapterGrant {
                level: HostLevel::Admin,
                scope: HostScope::All,
                admission: false,
            },
        };
        let ctx = ReqCtx::attributed(
            PeerCred {
                uid: Some(nix::unistd::geteuid().as_raw()),
                pid: Some(std::process::id() as i32),
            },
            Via::Main,
            &envelope,
            Some(&label),
        );
        assert_eq!(ctx.actor.class, ActorClass::Adapter);
        assert_eq!(
            crate::policy::require_approval_terminal(&ctx, false)
                .await
                .unwrap_err()
                .code(),
            ErrorCode::PolicyDenied
        );
    }

    #[tokio::test]
    async fn only_one_decision_and_one_matching_claim_can_commit() {
        let rig = Rig::new().await;
        let requester = ctx(Via::Agent, Some("ai:publisher"));
        let human = ctx(Via::Main, Some("human:operator"));
        let row = rig.call(&requester, create()).await.unwrap();
        // Exercise the inbox after authorization, independent of the terminal check.
        let approved = rig.call(&human, decide(&row)).await.unwrap();
        assert_eq!(approved.state, ApprovalState::Approved);
        assert_eq!(approved.decider.as_deref(), Some("human:operator"));
        assert_eq!(approved.decision_note.as_deref(), Some("Looks good"));
        assert_eq!(
            rig.call(&human, decide(&row)).await.unwrap_err().code(),
            ErrorCode::ApprovalConflict
        );

        let mut wrong = binding(&row);
        wrong.subject_sha256 = Some("b".repeat(64));
        for mismatch in [
            wrong.clone(),
            ApprovalBinding {
                kind: "repo.push".into(),
                ..binding(&row)
            },
            ApprovalBinding {
                subject: "other-notes".into(),
                ..binding(&row)
            },
            ApprovalBinding {
                subject_sha256: None,
                ..binding(&row)
            },
        ] {
            assert_eq!(
                rig.call(&requester, Request::ApprovalConsume(mismatch))
                    .await
                    .unwrap_err()
                    .code(),
                ErrorCode::ApprovalConflict
            );
        }
        assert_eq!(
            rig.call(
                &ctx(Via::Agent, Some("ai:other")),
                Request::ApprovalConsume(binding(&row))
            )
            .await
            .unwrap_err()
            .code(),
            ErrorCode::ApprovalNotFound
        );

        let (one, two) = tokio::join!(
            rig.call(&requester, Request::ApprovalConsume(binding(&row))),
            rig.call(&requester, Request::ApprovalConsume(binding(&row)))
        );
        let (ok, err) = if one.is_ok() { (one, two) } else { (two, one) };
        assert_eq!(ok.unwrap().state, ApprovalState::Consumed);
        assert_eq!(err.unwrap_err().code(), ErrorCode::ApprovalConflict);

        rig.audit.close(Duration::from_secs(3)).await;
        for path in [rig.paths.audit_log(), rig.paths.audit_security_log()] {
            let log = std::fs::read_to_string(path).unwrap();
            let lines: Vec<Record> = log
                .lines()
                .map(|line| serde_json::from_str(line).unwrap())
                .collect();
            let records: Vec<_> = lines
                .iter()
                .filter(|line| line.phase == Phase::Approval)
                .filter_map(|line| line.approval.as_ref())
                .collect();
            assert_eq!(
                records
                    .iter()
                    .map(|entry| entry.state.as_str())
                    .collect::<Vec<_>>(),
                ["pending", "approved", "consumed"]
            );
            assert_eq!(records[1].decider.as_deref(), Some("human:operator"));
            assert!(!log.contains("Looks good"));
        }
    }

    #[tokio::test]
    async fn approval_transitions_fail_closed_if_the_security_audit_is_unavailable() {
        let rig = Rig::new().await;
        let requester = ctx(Via::Agent, Some("ai:publisher"));
        let human = ctx(Via::Main, None);
        let pending = rig.call(&requester, create()).await.unwrap();
        let accepted = rig.call(&requester, create()).await.unwrap();
        rig.call(&human, decide(&accepted)).await.unwrap();
        rig.audit.close(Duration::from_secs(3)).await;

        let mut config = AuditConfig::new(&rig.paths);
        config.security.dir = rig.paths.audit_security_log();
        let audit = Audit::with_config(config);
        for (caller, request, id, state) in [
            (
                &human,
                decide(&pending),
                &pending.id,
                ApprovalState::Pending,
            ),
            (
                &requester,
                Request::ApprovalConsume(binding(&accepted)),
                &accepted.id,
                ApprovalState::Approved,
            ),
        ] {
            let result = rig.inbox.handle(caller, request, &audit, None).await;
            assert_eq!(result.unwrap_err().code(), ErrorCode::AuditUnavailable);
            assert_eq!(rig.inbox.repo.get(id).await.unwrap().unwrap().state, state);
        }
        audit.close(Duration::from_secs(3)).await;
    }

    #[tokio::test]
    async fn a_disconnected_caller_cannot_interrupt_an_admitted_claim() {
        use std::sync::Arc;

        let rig = Rig::new().await;
        let human = ctx(Via::Main, None);
        let row = rig.call(&human, create()).await.unwrap();
        rig.call(&human, decide(&row)).await.unwrap();

        let paths = Arc::new(rig.paths.clone());
        let audit = Arc::new(rig.audit);
        let db = Database::new(&paths.db()).await.unwrap();
        let pool = db.pool().clone();
        let supervisor = Arc::new(
            crate::supervisor::Supervisor::new(db, Arc::clone(&paths))
                .await
                .unwrap(),
        );
        let mut handler =
            crate::handlers::RequestHandler::with_audit(supervisor, Arc::clone(&audit));
        handler
            .load_approvals(&oxidepm_core::DaemonConfig::default())
            .await
            .unwrap();

        // Delay the state change so the caller can disconnect after the claim was admitted.
        let write_lock = pool.begin_with("BEGIN IMMEDIATE").await.unwrap();
        let claim = Request::ApprovalConsume(binding(&row));
        let caller = tokio::spawn(async move { handler.guarded(&human, claim).await });
        tokio::time::timeout(Duration::from_secs(5), async {
            while !std::fs::read_to_string(paths.audit_log())
                .unwrap_or_default()
                .lines()
                .any(|line| {
                    let Ok(record) = serde_json::from_str::<Record>(line) else {
                        return false;
                    };
                    record.phase == Phase::Decision
                        && record.op.as_deref() == Some("approval.consume")
                        && record.approval.is_some()
                })
            {
                tokio::time::sleep(Duration::from_millis(15)).await;
            }
        })
        .await
        .expect("the claim was admitted");
        caller.abort();
        assert!(caller.await.unwrap_err().is_cancelled());
        write_lock.rollback().await.unwrap();

        tokio::time::timeout(Duration::from_secs(3), async {
            while rig.inbox.repo.get(&row.id).await.unwrap().unwrap().state
                != ApprovalState::Consumed
            {
                tokio::time::sleep(Duration::from_millis(15)).await;
            }
        })
        .await
        .expect("the admitted claim finished");
        audit.close(Duration::from_secs(3)).await;
    }

    #[tokio::test]
    async fn requests_and_approved_grants_expire_on_either_clock() {
        let rig = Rig::new().await;
        let requester = ctx(Via::Agent, Some("ai:publisher"));
        let human = ctx(Via::Main, None);
        let pending = rig.call(&requester, create()).await.unwrap();
        let accepted = rig.call(&requester, create()).await.unwrap();
        rig.call(&human, decide(&accepted)).await.unwrap();
        {
            let mut guard = rig.inbox.deadlines.lock().await;
            let deadlines = guard.as_mut().unwrap();
            deadlines.get_mut(&pending.id).unwrap().monotonic = Instant::now();
            deadlines.get_mut(&accepted.id).unwrap().wall = Utc::now();
        }
        assert_eq!(
            rig.call(&human, decide(&pending)).await.unwrap_err().code(),
            ErrorCode::ApprovalExpired
        );
        assert_eq!(
            rig.call(&requester, Request::ApprovalConsume(binding(&accepted)))
                .await
                .unwrap_err()
                .code(),
            ErrorCode::ApprovalExpired
        );
        for id in [pending.id, accepted.id] {
            assert_eq!(
                rig.inbox.repo.get(&id).await.unwrap().unwrap().state,
                ApprovalState::Expired
            );
        }
        rig.audit.close(Duration::from_secs(3)).await;
    }

    #[tokio::test]
    async fn pending_limits_are_shared_across_agent_labels_and_enforced_globally() {
        let rig = Rig::new().await;
        for n in 0..16 {
            rig.call(
                &ctx(Via::Agent, Some(&format!("ai:publisher-{n}"))),
                create(),
            )
            .await
            .unwrap();
        }
        assert_eq!(
            rig.call(&ctx(Via::Agent, Some("ai:other")), create())
                .await
                .unwrap_err()
                .code(),
            ErrorCode::RateLimited
        );
        for name in ["docs", "notes", "changelog"] {
            let actor = ActorId::adapter(name, Via::AdapterChannel);
            let mut adapter = ctx(Via::AdapterChannel, None);
            adapter.actor = actor;
            for _ in 0..16 {
                rig.call(&adapter, create()).await.unwrap();
            }
        }
        assert_eq!(
            rig.call(&ctx(Via::Main, None), create())
                .await
                .unwrap_err()
                .code(),
            ErrorCode::RateLimited
        );
        rig.audit.close(Duration::from_secs(3)).await;
    }

    fn adapter(name: &str) -> ReqCtx {
        let mut caller = ctx(Via::AdapterChannel, None);
        caller.actor = ActorId::adapter(name, Via::AdapterChannel);
        caller
    }

    fn addressed(handler: &str, payload: &str) -> Request {
        Request::ApprovalRequest(ApprovalInput {
            kind: "ledger.move".into(),
            subject: "move row 7".into(),
            subject_sha256: None,
            purpose: "Move the row".into(),
            ttl_secs: None,
            handler: Some(handler.into()),
            payload: Some(payload.into()),
        })
    }

    fn list(handled_by_me: bool) -> Request {
        Request::ApprovalList {
            state: None,
            offset: 0,
            handled_by_me,
        }
    }

    async fn listed(rig: &Rig, caller: &ReqCtx, handled_by_me: bool) -> Result<Vec<Approval>> {
        match rig
            .inbox
            .handle(caller, list(handled_by_me), &rig.audit, None)
            .await?
        {
            Response::Approvals { approvals, .. } => Ok(approvals),
            other => panic!("unexpected reply: {other:?}"),
        }
    }

    #[tokio::test]
    async fn the_payload_digest_is_set_and_must_match_when_given() {
        let rig = Rig::new().await;
        let agent = ctx(Via::Agent, Some("ai:planner"));
        let payload = r#"{"row":"r7","to":"done"}"#;
        let row = rig
            .call(&agent, addressed("ledger", payload))
            .await
            .unwrap();
        assert_eq!(row.payload.as_deref(), Some(payload));
        assert_eq!(row.handler.as_deref(), Some("ledger"));
        assert_eq!(
            row.subject_sha256.as_deref(),
            Some(payload_digest(payload).as_str())
        );

        let Request::ApprovalRequest(mut input) = addressed("ledger", payload) else {
            unreachable!()
        };
        input.subject_sha256 = Some(payload_digest(payload));
        rig.call(&agent, Request::ApprovalRequest(input.clone()))
            .await
            .unwrap();
        input.subject_sha256 = Some("a".repeat(64));
        let error = rig
            .call(&agent, Request::ApprovalRequest(input))
            .await
            .unwrap_err();
        assert_eq!(error.code(), ErrorCode::InvalidSpec);
        assert!(error.to_string().contains("does not match the payload"));
        // Control characters are removed before the digest is taken.
        let cleaned = rig
            .call(&agent, addressed("ledger", "a\nb\u{202e}c"))
            .await
            .unwrap();
        assert_eq!(cleaned.payload.as_deref(), Some("abc"));
        assert_eq!(
            cleaned.subject_sha256.as_deref(),
            Some(payload_digest("abc").as_str())
        );
        rig.audit.close(Duration::from_secs(3)).await;
    }

    #[tokio::test]
    async fn an_adapter_cannot_address_another_adapter() {
        let rig = Rig::new().await;
        let error = rig
            .call(&adapter("notes"), addressed("ledger", "{}"))
            .await
            .unwrap_err();
        assert_eq!(error.code(), ErrorCode::PolicyDenied);
        assert!(error.to_string().contains("cannot address"));
        // Without a handler an adapter still files its own requests.
        let own = rig.call(&adapter("notes"), create()).await.unwrap();
        assert_eq!(own.handler, None);
        for caller in [
            ctx(Via::Main, Some("human:operator")),
            ctx(Via::Main, Some("ai:planner")),
            ctx(Via::Agent, Some("ai:planner")),
        ] {
            rig.call(&caller, addressed("ledger", "{}")).await.unwrap();
        }
        rig.audit.close(Duration::from_secs(3)).await;
    }

    #[tokio::test]
    async fn only_the_named_adapter_can_list_show_and_consume_a_handled_request() {
        let rig = Rig::new().await;
        let agent = ctx(Via::Agent, Some("ai:planner"));
        let human = ctx(Via::Main, Some("human:operator"));
        let (ledger, other) = (adapter("ledger"), adapter("notes"));
        let row = rig.call(&agent, addressed("ledger", "{}")).await.unwrap();
        let show = Request::ApprovalShow { id: row.id.clone() };

        assert_eq!(
            listed(&rig, &ledger, true).await.unwrap(),
            vec![row.clone()]
        );
        assert_eq!(rig.call(&ledger, show.clone()).await.unwrap(), row);
        // The label's own list is unchanged: the handler is not the requester.
        assert!(listed(&rig, &ledger, false).await.unwrap().is_empty());
        assert_eq!(
            listed(&rig, &agent, false).await.unwrap(),
            vec![row.clone()]
        );
        assert_eq!(
            listed(&rig, &human, false).await.unwrap(),
            vec![row.clone()]
        );

        // another adapter sees nothing of it
        assert!(listed(&rig, &other, true).await.unwrap().is_empty());
        assert!(listed(&rig, &other, false).await.unwrap().is_empty());
        for request in [
            show.clone(),
            Request::ApprovalCancel { id: row.id.clone() },
            Request::ApprovalConsume(binding(&row)),
        ] {
            assert_eq!(
                rig.call(&other, request).await.unwrap_err().code(),
                ErrorCode::ApprovalNotFound
            );
        }
        // an adapter handler cannot cancel
        assert_eq!(
            rig.call(&ledger, Request::ApprovalCancel { id: row.id.clone() })
                .await
                .unwrap_err()
                .code(),
            ErrorCode::ApprovalNotFound
        );

        // still pending: a claim needs a decision first
        assert_eq!(
            rig.call(&ledger, Request::ApprovalConsume(binding(&row)))
                .await
                .unwrap_err()
                .code(),
            ErrorCode::ApprovalConflict
        );
        rig.call(&human, decide(&row)).await.unwrap();

        // the requester cannot consume a handled request
        assert_eq!(
            rig.call(&agent, Request::ApprovalConsume(binding(&row)))
                .await
                .unwrap_err()
                .code(),
            ErrorCode::ApprovalNotFound
        );
        assert_eq!(
            rig.call(&other, Request::ApprovalConsume(binding(&row)))
                .await
                .unwrap_err()
                .code(),
            ErrorCode::ApprovalNotFound
        );
        let mut wrong = binding(&row);
        wrong.subject_sha256 = Some("b".repeat(64));
        assert_eq!(
            rig.call(&ledger, Request::ApprovalConsume(wrong))
                .await
                .unwrap_err()
                .code(),
            ErrorCode::ApprovalConflict
        );
        let consumed = rig
            .call(&ledger, Request::ApprovalConsume(binding(&row)))
            .await
            .unwrap();
        assert_eq!(consumed.state, ApprovalState::Consumed);
        assert_eq!(
            rig.call(&ledger, Request::ApprovalConsume(binding(&row)))
                .await
                .unwrap_err()
                .code(),
            ErrorCode::ApprovalConflict
        );
        // the state filter is honoured
        let consumed_only = Request::ApprovalList {
            state: Some(ApprovalState::Consumed),
            offset: 0,
            handled_by_me: true,
        };
        match rig
            .inbox
            .handle(&ledger, consumed_only, &rig.audit, None)
            .await
            .unwrap()
        {
            Response::Approvals { approvals, .. } => assert_eq!(approvals.len(), 1),
            other => panic!("{other:?}"),
        }
        rig.audit.close(Duration::from_secs(3)).await;
    }

    #[tokio::test]
    async fn list_handled_by_me_is_refused_for_non_adapters() {
        let rig = Rig::new().await;
        for caller in [
            ctx(Via::Main, Some("human:operator")),
            ctx(Via::Main, Some("ai:planner")),
            ctx(Via::Agent, None),
        ] {
            let error = listed(&rig, &caller, true).await.unwrap_err();
            assert_eq!(error.code(), ErrorCode::InvalidSpec);
        }
        rig.audit.close(Duration::from_secs(3)).await;
    }

    #[tokio::test]
    async fn handler_pending_cap_is_enforced() {
        let rig = Rig::new().await;
        // Two ways in share the 16 places so that the requester caps are not reached first.
        for n in 0..16 {
            let caller = if n % 2 == 0 {
                ctx(Via::Agent, Some("ai:planner"))
            } else {
                ctx(Via::Main, Some("ai:planner"))
            };
            rig.call(&caller, addressed("ledger", "{}")).await.unwrap();
        }
        let late = ctx(Via::Main, Some("human:operator"));
        let error = rig
            .call(&late, addressed("ledger", "{}"))
            .await
            .unwrap_err();
        assert_eq!(error.code(), ErrorCode::RateLimited);
        assert!(error
            .to_string()
            .contains("the handler has too many pending approvals"));
        rig.call(&late, addressed("notes", "{}")).await.unwrap();
        rig.call(&late, create()).await.unwrap();
        rig.audit.close(Duration::from_secs(3)).await;
    }
}
