//! Admission decisions and the published view of stored holds.

use std::collections::HashMap;
use std::sync::{Arc, Weak};
use std::time::Duration;

use chrono::{DateTime, TimeDelta, Utc};
use oxidepm_core::actor::{ActorClass, ActorId, Via};
use oxidepm_core::{Error, Result, Selector, Tier};
use oxidepm_db::{AppHold, NewHold};
use oxidepm_ipc::{PlannedItem, Request};
use parking_lot::Mutex;
use tokio::sync::{watch, Notify};
use tracing::warn;

use super::actor::AbortOnDrop;
use super::handle::{AppId, Cause, HandleKind, ProcessHandle};
use super::Supervisor;
use crate::audit::{self, Audit, HoldAudit, Phase, Record, Target};
use crate::policy::{self, AdapterGrant};

pub(super) type HoldView = watch::Receiver<Option<Arc<AppHold>>>;

/// The same decision is used for real launches and dry runs. A deadline is exclusive.
pub(super) fn admission(
    hold: Option<&AppHold>,
    cause: Cause,
    now: DateTime<Utc>,
) -> Option<&AppHold> {
    hold.filter(|hold| {
        hold.value.expires.is_none_or(|at| now < at)
            && (cause != Cause::Crash || hold.value.gate_crash_restarts)
    })
}

type HoldSlot = watch::Sender<Option<Arc<AppHold>>>;

#[derive(Default)]
pub(super) struct Holds {
    slots: Mutex<HashMap<AppId, Arc<HoldSlot>>>,
    pub(super) mutations: tokio::sync::Mutex<()>,
    changed: Notify,
}

impl Holds {
    pub(super) fn load(rows: Vec<AppHold>) -> Result<Self> {
        let holds = Self::default();
        for hold in rows {
            if !matches!(
                ActorId::from_wire(&hold.value.setter, Via::Internal).map(|a| a.class),
                Some(ActorClass::Human | ActorClass::Adapter)
            ) || clean_reason(&hold.value.reason).is_err()
            {
                return Err(Error::DbError(format!(
                    "invalid hold for app {}",
                    hold.app_id
                )));
            }
            holds.publish(hold.app_id, Some(hold));
        }
        Ok(holds)
    }

    fn slot(&self, id: AppId) -> Arc<HoldSlot> {
        self.slots
            .lock()
            .entry(id)
            .or_insert_with(|| Arc::new(watch::channel(None).0))
            .clone()
    }

    pub(super) fn subscribe(&self, id: AppId) -> HoldView {
        self.slot(id).subscribe()
    }

    fn stored(&self, id: AppId) -> Option<Arc<AppHold>> {
        self.slots.lock().get(&id)?.borrow().clone()
    }

    pub(super) fn effective(
        &self,
        id: AppId,
        cause: Cause,
        now: DateTime<Utc>,
    ) -> Option<Arc<AppHold>> {
        self.stored(id)
            .filter(|hold| admission(Some(hold), cause, now).is_some())
    }

    pub(super) fn remove(&self, id: AppId) {
        self.slots.lock().remove(&id);
        self.changed.notify_one();
    }

    fn publish(&self, id: AppId, hold: Option<AppHold>) {
        self.slot(id).send_replace(hold.map(Arc::new));
        self.changed.notify_one();
    }

    fn timed(&self) -> Vec<(Arc<AppHold>, DateTime<Utc>)> {
        self.slots
            .lock()
            .values()
            .filter_map(|slot| {
                let hold = slot.borrow().clone()?;
                let expires = hold.value.expires?;
                Some((hold, expires))
            })
            .collect()
    }
}

pub(crate) enum HoldChange {
    Set(NewHold),
    Clear,
}

impl HoldChange {
    pub(crate) fn from_request(
        request: &Request,
        actor: &ActorId,
        now: DateTime<Utc>,
    ) -> Result<Self> {
        let Request::SetHold {
            reason,
            expires,
            gate_crash_restarts,
            ..
        } = request
        else {
            return match request {
                Request::ClearHold { .. } => Ok(Self::Clear),
                _ => Err(Error::Internal("expected a hold request".into())),
            };
        };
        let reason = clean_reason(reason)?.to_string();
        let expires = expires
            .as_deref()
            .map(|text| {
                DateTime::parse_from_rfc3339(text)
                    .map(|date| date.to_utc())
                    .map_err(|_| {
                        Error::BadRequest("hold expiry must be an RFC 3339 timestamp".into())
                    })
            })
            .transpose()?;
        if expires.is_some_and(|at| at <= now) {
            return Err(Error::BadRequest(
                "hold expiry must be in the future".into(),
            ));
        }
        if actor.class == ActorClass::Adapter
            && expires.is_none_or(|at| at - now > TimeDelta::hours(24))
        {
            return Err(Error::BadRequest(
                "adapter holds need an expiry within 24 hours".into(),
            ));
        }
        Ok(Self::Set(NewHold {
            reason,
            expires,
            setter: actor.wire(),
            set_at: now,
            gate_crash_restarts: *gate_crash_restarts,
        }))
    }
}

fn clean_reason(reason: &str) -> Result<&str> {
    let trimmed = reason.trim();
    if trimmed.is_empty()
        || trimmed.len() > 256
        || reason
            .chars()
            .any(|c| c.is_control() || matches!(c, '\u{2028}' | '\u{2029}'))
    {
        return Err(Error::BadRequest(
            "hold reason must be one nonempty line of at most 256 bytes without control characters"
                .into(),
        ));
    }
    Ok(trimmed)
}

fn check_owner(hold: Option<&AppHold>, actor: &ActorId) -> Result<()> {
    if actor.class == ActorClass::Adapter
        && hold.is_some_and(|hold| hold.value.setter != actor.wire())
    {
        return Err(Error::PolicyDenied(
            "the active hold belongs to another actor".into(),
        ));
    }
    Ok(())
}

pub(super) fn held_restart(name: &str) -> Error {
    Error::Busy(format!(
        "app '{name}' is held. See oxidepm status --json for the reason"
    ))
}

pub(super) fn has_live_child(handle: &ProcessHandle, supervisor: &Supervisor) -> bool {
    if handle.kind == HandleKind::Process {
        return handle.snapshot().state.pid.is_some();
    }
    handle.snapshot().children.iter().any(|id| {
        supervisor
            .registry
            .get(*id)
            .is_some_and(|child| child.snapshot().state.pid.is_some())
    })
}

impl Supervisor {
    pub(super) fn effective_hold(
        &self,
        handle: &ProcessHandle,
        cause: Cause,
    ) -> Option<Arc<AppHold>> {
        self.store().holds.effective(
            handle.snapshot().parent_id.unwrap_or(handle.id),
            cause,
            Utc::now(),
        )
    }

    pub(crate) fn resolve_hold(&self, app: &Selector) -> Result<u32> {
        let handle = match app {
            Selector::ById(id) => self.registry.get(*id),
            Selector::ByName(name) => self.registry.by_name(name),
            _ => {
                return Err(Error::InvalidSelector(
                    "hold and release require one app name or ID".into(),
                ))
            }
        }
        .ok_or_else(|| Error::AppNotFound(app.to_string()))?;
        if let Some(parent) = handle.snapshot().parent_id {
            let name = self
                .registry
                .get(parent)
                .map_or_else(|| parent.to_string(), |h| h.snapshot().spec.name.clone());
            return Err(Error::InvalidSelector(format!(
                "use cluster '{name}' for holds on its instances"
            )));
        }
        Ok(handle.id)
    }

    pub(crate) fn check_hold_owner(&self, id: u32, actor: &ActorId) -> Result<()> {
        check_owner(
            self.store()
                .holds
                .effective(id, Cause::User, Utc::now())
                .as_deref(),
            actor,
        )
    }

    pub(crate) fn plan_hold(
        &self,
        id: u32,
        actor: &ActorId,
        change: HoldChange,
    ) -> Result<PlannedItem> {
        self.refuse_if_closed()?;
        let name = self
            .registry
            .get(id)
            .ok_or_else(|| Error::AppNotFound(id.to_string()))?
            .snapshot()
            .spec
            .name
            .clone();
        self.check_hold_owner(id, actor)?;
        Ok(match change {
            HoldChange::Set(value) => {
                PlannedItem::new(Some(id), name, "set_hold").detail(wait_description(&value))
            }
            HoldChange::Clear => PlannedItem::new(Some(id), name, "clear_hold"),
        })
    }

    pub(crate) async fn change_hold(
        &self,
        id: u32,
        actor: &ActorId,
        grant: Option<&AdapterGrant>,
        request: &Request,
    ) -> Result<(String, HoldAudit)> {
        let store = self.store();
        let _mutation = store.holds.mutations.lock().await;
        self.refuse_if_closed()?;
        let handle = self
            .registry
            .get(id)
            .ok_or_else(|| Error::AppNotFound(id.to_string()))?;
        let name = handle.snapshot().spec.name.clone();
        let classified = policy::classify(request, false);
        policy::authorize(
            actor,
            grant,
            &classified,
            vec![id],
            &self.target_views(&[id]),
        )?;
        let now = Utc::now();
        let current = store.holds.effective(id, Cause::User, now);
        check_owner(current.as_deref(), actor)?;
        let change = HoldChange::from_request(request, actor, now)?;
        match change {
            HoldChange::Set(value) => {
                let hold = store.set_hold(id, value).await?;
                let audit =
                    HoldAudit::stored(&hold, if current.is_some() { "replaced" } else { "set" });
                store.holds.publish(id, Some(hold));
                Ok((format!("Hold set for {name}"), audit))
            }
            HoldChange::Clear => {
                let audit = if let Some(hold) = current {
                    if !store.clear_hold(id, &hold.revision).await? {
                        return Err(Error::DbError(format!(
                            "hold changed in storage for app {id}"
                        )));
                    }
                    store.holds.publish(id, None);
                    HoldAudit::stored(&hold, "cleared")
                } else {
                    if store.record_by_id(id).await?.is_none() {
                        return Err(Error::AppNotFound(id.to_string()));
                    }
                    HoldAudit {
                        outcome: Some("noop".into()),
                        ..HoldAudit::default()
                    }
                };
                Ok((format!("Hold cleared for {name}"), audit))
            }
        }
    }

    /// Expiry uses the scheduled revision so a replacement can never be cleared by an old tick.
    pub(super) async fn expire_hold(
        &self,
        scheduled: &AppHold,
        now: DateTime<Utc>,
        audit: &Audit,
    ) -> Result<()> {
        let store = self.store();
        let _mutation = store.holds.mutations.lock().await;
        if scheduled.value.expires.is_none_or(|at| at > now)
            || !store
                .holds
                .stored(scheduled.app_id)
                .is_some_and(|h| h.revision == scheduled.revision)
        {
            return Ok(());
        }
        if !store
            .clear_hold(scheduled.app_id, &scheduled.revision)
            .await?
        {
            return Err(Error::DbError(format!(
                "hold changed in storage for app {}",
                scheduled.app_id
            )));
        }
        store.holds.publish(scheduled.app_id, None);
        let mut record = Record::new(Phase::Result);
        record.req = Some(audit.next_req());
        record.actor = Some(audit::ActorView::of(
            &ActorId::system("hold-expiry"),
            None,
            None,
        ));
        record.op = Some("expire_hold".into());
        record.tier = Some(Tier::Caution.as_str().into());
        record.targets = Some(vec![Target {
            id: Some(scheduled.app_id),
            name: self.registry.get(scheduled.app_id).map_or_else(
                || scheduled.app_id.to_string(),
                |h| h.snapshot().spec.name.clone(),
            ),
        }]);
        record.ok = Some(true);
        record.changed = Some(1);
        record.hold = Some(HoldAudit::stored(scheduled, "expired"));
        audit.queue(
            record,
            audit::lanes_for(ActorClass::System, Tier::Caution, false)
                .expect("caution activity is audited"),
        );
        Ok(())
    }

    async fn expire_due_holds(&self, audit: &Audit) -> Duration {
        const RECHECK: Duration = Duration::from_secs(60);
        let mut sleep = RECHECK;
        let now = Utc::now();
        for (hold, expires) in self.store().holds.timed() {
            if expires <= now {
                if let Err(error) = self.expire_hold(&hold, now, audit).await {
                    warn!(
                        "Could not clear expired hold for app {}: {error}",
                        hold.app_id
                    );
                    sleep = sleep.min(Duration::from_secs(1));
                }
            } else {
                sleep = sleep.min((expires - now).to_std().unwrap_or(RECHECK));
            }
        }
        sleep
    }

    pub(crate) async fn start_hold_expiry(self: &Arc<Self>, audit: Arc<Audit>) {
        let initial_delay = self.expire_due_holds(&audit).await;
        let weak = Arc::downgrade(self);
        let store = self.store().clone();
        let task = tokio::spawn(async move {
            let mut delay = initial_delay;
            loop {
                tokio::select! {
                    _ = tokio::time::sleep(delay) => {}
                    _ = store.holds.changed.notified() => {}
                }
                let Some(supervisor) = Weak::upgrade(&weak) else {
                    break;
                };
                delay = supervisor.expire_due_holds(&audit).await;
            }
        });
        *self.hold_expiry.lock() = Some(AbortOnDrop::new(task));
    }
}

pub(super) fn wait_description(hold: &NewHold) -> String {
    match hold.expires {
        Some(at) => format!("{} (until {})", hold.reason, at.to_rfc3339()),
        None => format!("{} (indefinite)", hold.reason),
    }
}

#[cfg(test)]
mod timestamp_tests {
    use super::*;

    #[allow(dead_code)]
    mod cases {
        include!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../oxidepm-core/tests/fixtures/timestamp_cases.rs"
        ));
    }

    fn at(secs: i64, nanos: u32) -> DateTime<Utc> {
        DateTime::from_timestamp(secs, nanos).unwrap()
    }

    fn parts(time: DateTime<Utc>) -> (i64, u32) {
        (time.timestamp(), time.timestamp_subsec_nanos())
    }

    /// 2026-12-10T12:34:56Z
    const BASE: i64 = 1_796_906_096;

    fn set_hold(expires: &str) -> Request {
        Request::SetHold {
            app: Selector::parse("worker"),
            reason: "Maintenance".into(),
            expires: Some(expires.into()),
            gate_crash_restarts: true,
        }
    }

    fn expiry(request: &Request, actor: &ActorId, now: DateTime<Utc>) -> Option<DateTime<Utc>> {
        match HoldChange::from_request(request, actor, now) {
            Ok(HoldChange::Set(hold)) => hold.expires,
            Ok(HoldChange::Clear) => panic!("expected a hold"),
            Err(_) => None,
        }
    }

    #[test]
    fn hold_expiry_is_read_with_the_strict_rfc3339_profile() {
        let operator = ActorId::new(ActorClass::Human, "cli", Via::Main);
        let earliest = at(-377_705_023_201, 0);
        cases::check_timestamp_reader(cases::Profile::Strict, |text| {
            expiry(&set_hold(text), &operator, earliest).map(parts)
        });
    }

    #[test]
    fn an_expiry_must_be_after_now_and_within_a_day_for_adapters() {
        let operator = ActorId::new(ActorClass::Human, "cli", Via::Main);
        let adapter = ActorId::adapter("guard", Via::Agent);
        let now = at(BASE, 500_000_000);
        let text = set_hold;
        assert_eq!(
            expiry(&text("2026-12-10T12:34:56.5Z"), &operator, now),
            None
        );
        assert_eq!(
            expiry(&text("2026-12-10T12:34:56.500000001Z"), &operator, now),
            Some(at(BASE, 500_000_001))
        );
        let day = 86_400;
        assert_eq!(
            expiry(&text("2026-12-11T05:34:56.5-07:00"), &adapter, now),
            Some(at(BASE + day, 500_000_000))
        );
        assert_eq!(
            expiry(&text("2026-12-11T12:34:56.500000001Z"), &adapter, now),
            None
        );
        assert!(HoldChange::from_request(
            &Request::SetHold {
                app: Selector::parse("worker"),
                reason: "Maintenance".into(),
                expires: None,
                gate_crash_restarts: true,
            },
            &adapter,
            now
        )
        .is_err());
    }

    #[test]
    fn the_wait_text_names_the_expiry_with_a_plus_zero_offset() {
        let hold = |expires: Option<DateTime<Utc>>| NewHold {
            reason: "Maintenance".into(),
            expires,
            setter: "human:cli".into(),
            set_at: at(BASE, 0),
            gate_crash_restarts: true,
        };
        for ((secs, nanos), want) in [
            ((BASE, 0), "Maintenance (until 2026-12-10T12:34:56+00:00)"),
            (
                (BASE, 120_000_000),
                "Maintenance (until 2026-12-10T12:34:56.120+00:00)",
            ),
            (
                (BASE, 123_400_000),
                "Maintenance (until 2026-12-10T12:34:56.123400+00:00)",
            ),
            (
                (BASE, 123_456_789),
                "Maintenance (until 2026-12-10T12:34:56.123456789+00:00)",
            ),
        ] {
            assert_eq!(wait_description(&hold(Some(at(secs, nanos)))), want);
        }
        assert_eq!(wait_description(&hold(None)), "Maintenance (indefinite)");
    }
}
