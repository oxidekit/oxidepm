//! Persistent approval inbox.

use chrono::{DateTime, SecondsFormat, Utc};
use oxidepm_core::approval::{Approval, ApprovalState};
use oxidepm_core::{Error, Result};
use sqlx::{
    sqlite::{SqlitePool, SqliteRow},
    AssertSqlSafe, QueryBuilder, Row, Sqlite,
};

// A page of maximum-length rows fits in an adapter host reply.
pub const PAGE_SIZE: u32 = 32;
const MAX_PENDING_PER_ACTOR: i64 = 16;
const MAX_PENDING: i64 = 64;
const MAX_PENDING_PER_HANDLER: i64 = 16;
// Named columns keep a row the same shape for a connection that opened before a migration added one.
const COLUMNS: &str =
    "id, requester, requester_via, kind, subject, subject_sha256, purpose, state, \
     created_at, expires_at, decider, decided_at, decision_note, consumed_at, handler, payload";

pub struct ApprovalsRepository {
    pool: SqlitePool,
}

impl ApprovalsRepository {
    pub(crate) fn new(pool: SqlitePool) -> Self {
        Self { pool }
    }

    pub async fn create(&self, row: &Approval, requester_key: &str) -> Result<()> {
        // The counts and insert share the same SQLite write statement.
        let inserted = sqlx::query(
            "INSERT INTO approvals (
                id, requester, requester_via, requester_key, kind, subject, subject_sha256,
                purpose, state, created_at, expires_at, handler, payload
             )
             SELECT ?, ?, ?, ?, ?, ?, ?, ?, 'pending', ?, ?, ?, ?
             WHERE (SELECT COUNT(*) FROM approvals WHERE state = 'pending') < ?
               AND (SELECT COUNT(*) FROM approvals WHERE state = 'pending' AND requester_key = ?) < ?
               AND (? IS NULL OR (SELECT COUNT(*) FROM approvals WHERE state = 'pending' AND handler = ?) < ?)",
        )
        .bind(&row.id)
        .bind(&row.requester)
        .bind(&row.requester_via)
        .bind(requester_key)
        .bind(&row.kind)
        .bind(&row.subject)
        .bind(&row.subject_sha256)
        .bind(&row.purpose)
        .bind(stamp(row.created_at))
        .bind(stamp(row.expires_at))
        .bind(&row.handler)
        .bind(&row.payload)
        .bind(MAX_PENDING)
        .bind(requester_key)
        .bind(MAX_PENDING_PER_ACTOR)
        .bind(&row.handler)
        .bind(&row.handler)
        .bind(MAX_PENDING_PER_HANDLER)
        .execute(&self.pool)
        .await
        .map_err(db_error)?;
        if inserted.rows_affected() == 0 {
            if let Some(handler) = &row.handler {
                let pending: i64 = sqlx::query_scalar(
                    "SELECT COUNT(*) FROM approvals WHERE state = 'pending' AND handler = ?",
                )
                .bind(handler)
                .fetch_one(&self.pool)
                .await
                .map_err(db_error)?;
                if pending >= MAX_PENDING_PER_HANDLER {
                    return Err(Error::RateLimited(
                        "the handler has too many pending approvals".into(),
                    ));
                }
            }
            return Err(Error::RateLimited(
                "the pending approval limit was reached".into(),
            ));
        }
        Ok(())
    }

    pub async fn get(&self, id: &str) -> Result<Option<Approval>> {
        sqlx::query(AssertSqlSafe(format!(
            "SELECT {COLUMNS} FROM approvals WHERE id = ?"
        )))
        .bind(id)
        .fetch_optional(&self.pool)
        .await
        .map_err(db_error)?
        .as_ref()
        .map(decode)
        .transpose()
    }

    pub async fn active(&self) -> Result<Vec<Approval>> {
        sqlx::query(AssertSqlSafe(format!(
            "SELECT {COLUMNS} FROM approvals WHERE state = 'pending' OR state = 'approved'"
        )))
        .fetch_all(&self.pool)
        .await
        .map_err(db_error)?
        .iter()
        .map(decode)
        .collect()
    }

    pub async fn list(
        &self,
        owner: Option<(&str, Option<&str>)>,
        state: Option<ApprovalState>,
        offset: u32,
    ) -> Result<Vec<Approval>> {
        self.page(owner, None, state, offset).await
    }

    /// The rows addressed to one adapter, newest first.
    pub async fn list_handled(
        &self,
        handler: &str,
        state: Option<ApprovalState>,
        offset: u32,
    ) -> Result<Vec<Approval>> {
        self.page(None, Some(handler), state, offset).await
    }

    async fn page(
        &self,
        owner: Option<(&str, Option<&str>)>,
        handler: Option<&str>,
        state: Option<ApprovalState>,
        offset: u32,
    ) -> Result<Vec<Approval>> {
        let mut sql: QueryBuilder<Sqlite> =
            QueryBuilder::new(format!("SELECT {COLUMNS} FROM approvals WHERE 1 = 1"));
        if let Some(handler) = handler {
            sql.push(" AND handler = ").push_bind(handler);
        }
        if let Some((requester, via)) = owner {
            sql.push(" AND requester = ").push_bind(requester);
            if let Some(via) = via {
                sql.push(" AND requester_via = ").push_bind(via);
            }
        }
        if let Some(state) = state {
            sql.push(" AND state = ").push_bind(state.as_str());
        }
        sql.push(" ORDER BY created_at DESC, id DESC LIMIT ")
            .push_bind(PAGE_SIZE + 1)
            .push(" OFFSET ")
            .push_bind(offset)
            .build()
            .fetch_all(&self.pool)
            .await
            .map_err(db_error)?
            .iter()
            .map(decode)
            .collect()
    }

    pub async fn transition(
        &self,
        row: &Approval,
        previous: ApprovalState,
        still_live: impl FnOnce() -> bool + Send,
    ) -> Result<()> {
        use ApprovalState::{Approved, Cancelled, Consumed, Denied, Expired, Pending};

        let mut update: QueryBuilder<Sqlite> = QueryBuilder::new("UPDATE approvals SET state = ");
        update.push_bind(row.state.as_str());
        match (previous, row.state) {
            (Pending, Approved | Denied) if row.decider.is_some() && row.decided_at.is_some() => {
                update
                    .push(", decider = ")
                    .push_bind(&row.decider)
                    .push(", decided_at = ")
                    .push_bind(row.decided_at.map(stamp))
                    .push(", decision_note = ")
                    .push_bind(&row.decision_note);
            }
            (Approved, Consumed) if row.consumed_at.is_some() => {
                update
                    .push(", consumed_at = ")
                    .push_bind(row.consumed_at.map(stamp));
            }
            (Pending, Cancelled | Expired) | (Approved, Expired) => {}
            _ => {
                return Err(Error::ApprovalConflict(
                    "invalid approval transition".into(),
                ))
            }
        }
        update
            .push(" WHERE id = ")
            .push_bind(&row.id)
            .push(" AND state = ")
            .push_bind(previous.as_str());

        let mut tx = self.pool.begin().await.map_err(db_error)?;
        let updated = update.build().execute(&mut *tx).await.map_err(db_error)?;
        if updated.rows_affected() == 0 {
            return Err(Error::ApprovalConflict("the approval state changed".into()));
        }
        if !still_live() {
            return Err(Error::ApprovalExpired);
        }
        tx.commit().await.map_err(db_error)
    }
}

fn stamp(time: DateTime<Utc>) -> String {
    time.to_rfc3339_opts(SecondsFormat::Nanos, true)
}

fn decode(row: &SqliteRow) -> Result<Approval> {
    let date = |value: String| value.parse::<DateTime<Utc>>().map_err(db_error);
    let state: String = row.try_get("state").map_err(db_error)?;
    Ok(Approval {
        id: row.try_get("id").map_err(db_error)?,
        requester: row.try_get("requester").map_err(db_error)?,
        requester_via: row.try_get("requester_via").map_err(db_error)?,
        kind: row.try_get("kind").map_err(db_error)?,
        subject: row.try_get("subject").map_err(db_error)?,
        subject_sha256: row.try_get("subject_sha256").map_err(db_error)?,
        purpose: row.try_get("purpose").map_err(db_error)?,
        state: ApprovalState::from_wire(&state).ok_or_else(|| db_error("invalid state"))?,
        created_at: date(row.try_get("created_at").map_err(db_error)?)?,
        expires_at: date(row.try_get("expires_at").map_err(db_error)?)?,
        decider: row.try_get("decider").map_err(db_error)?,
        decided_at: row
            .try_get::<Option<String>, _>("decided_at")
            .map_err(db_error)?
            .map(date)
            .transpose()?,
        decision_note: row.try_get("decision_note").map_err(db_error)?,
        consumed_at: row
            .try_get::<Option<String>, _>("consumed_at")
            .map_err(db_error)?
            .map(date)
            .transpose()?,
        handler: row.try_get("handler").map_err(db_error)?,
        payload: row.try_get("payload").map_err(db_error)?,
    })
}

fn db_error(error: impl std::fmt::Display) -> Error {
    Error::DbError(format!("approvals: {error}"))
}
