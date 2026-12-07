//! The actors' handle to the database: the single owner of `desired_state` and of the order
//! in which intent is persisted (4.3).
//!
//! - `Start`: the spec, approvals and desired state commit before the pipeline starts (a new row is
//!   inserted `stopped` and flipped on the first successful launch);
//! - `Stop`: `set_desired(stopped)` before the child is terminated;
//! - `Delete`: the row goes first, and the actor exits only if that worked.

use super::handle::AppId;
use super::holds::Holds;
use oxidepm_core::{AppSpec, Desired, Result};
use oxidepm_db::{AppHold, AppLogSubscriptions, AppRecord, Database, NewHold};
use std::sync::Arc;

#[derive(Clone)]
pub struct AppStore {
    db: Arc<Database>,
    pub(super) holds: Arc<Holds>,
}

impl AppStore {
    pub async fn new(db: Arc<Database>) -> Result<Self> {
        let holds = Arc::new(Holds::load(db.holds().list().await?)?);
        Ok(Self { db, holds })
    }

    /// A new row. `AppAlreadyExists` if the name is taken.
    pub async fn insert(
        &self,
        spec: &AppSpec,
        parent: Option<AppId>,
        desired: Desired,
    ) -> Result<AppId> {
        self.db.apps().insert_with(spec, parent, desired).await
    }

    /// Insert the parent and its stopped instances in one transaction.
    pub async fn insert_group(
        &self,
        parent: &AppSpec,
        children: &[AppSpec],
        desired: Desired,
    ) -> Result<(AppId, Vec<AppId>)> {
        self.db
            .apps()
            .insert_group_with_desired(parent, children, desired)
            .await
    }

    /// Add instances to a cluster and update its parent spec in one transaction.
    pub async fn scale_up_group(
        &self,
        parent_id: AppId,
        parent: &AppSpec,
        new_children: &[AppSpec],
    ) -> Result<Vec<AppId>> {
        self.db
            .apps()
            .scale_up_group(parent_id, parent, new_children)
            .await
    }

    /// Remove cluster instances and update the parent spec in one transaction.
    pub async fn scale_down_group(
        &self,
        parent_id: AppId,
        parent: &AppSpec,
        remove_child_ids: &[AppId],
    ) -> Result<usize> {
        self.db
            .apps()
            .scale_down_group(parent_id, parent, remove_child_ids)
            .await
    }

    pub async fn apply_start(
        &self,
        id: AppId,
        spec: &AppSpec,
        log_subscriptions: &AppLogSubscriptions,
        created: bool,
    ) -> Result<()> {
        self.db
            .apps()
            .apply_start(
                id,
                spec,
                log_subscriptions,
                (!created).then_some(Desired::Running),
            )
            .await
    }

    /// Set the policy markers of `ids` in one transaction (`None` leaves a marker as it is).
    pub async fn set_markers(
        &self,
        ids: &[AppId],
        protected: Option<bool>,
        ai_control: Option<bool>,
    ) -> Result<usize> {
        self.db.apps().set_markers(ids, protected, ai_control).await
    }

    pub async fn set_desired(&self, id: AppId, desired: Desired) -> Result<()> {
        self.db.apps().set_desired(id, desired).await
    }

    pub async fn delete(&self, id: AppId) -> Result<bool> {
        let _mutation = self.holds.mutations.lock().await;
        let deleted = self.db.apps().delete(id).await?;
        self.holds.remove(id);
        Ok(deleted)
    }

    pub(super) async fn set_hold(&self, id: AppId, value: NewHold) -> Result<AppHold> {
        self.db.holds().set(id, value).await
    }

    pub(super) async fn clear_hold(&self, id: AppId, revision: &str) -> Result<bool> {
        self.db.holds().clear(id, revision).await
    }

    /// Every stored app, oldest first (unreadable rows as `Broken`).
    pub async fn records(&self) -> Result<Vec<AppRecord>> {
        self.db.apps().records().await
    }

    pub async fn record_by_id(&self, id: AppId) -> Result<Option<AppRecord>> {
        self.db.apps().record_by_id(id).await
    }

    pub async fn record_by_name(&self, name: &str) -> Result<Option<AppRecord>> {
        self.db.apps().record_by_name(name).await
    }
}
