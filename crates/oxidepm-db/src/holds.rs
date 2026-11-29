//! Persistent app admission holds.

use chrono::{DateTime, Utc};
use oxidepm_core::{Error, Result};
use sqlx::{
    sqlite::{SqlitePool, SqliteRow},
    Row,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewHold {
    pub reason: String,
    pub expires: Option<DateTime<Utc>>,
    pub setter: String,
    pub set_at: DateTime<Utc>,
    pub gate_crash_restarts: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppHold {
    pub app_id: u32,
    pub revision: String,
    pub value: NewHold,
}

pub struct HoldsRepository {
    pool: SqlitePool,
}

impl HoldsRepository {
    pub(crate) fn new(pool: SqlitePool) -> Self {
        Self { pool }
    }

    pub async fn list(&self) -> Result<Vec<AppHold>> {
        sqlx::query("SELECT * FROM app_holds ORDER BY app_id")
            .fetch_all(&self.pool)
            .await
            .map_err(db_error)?
            .iter()
            .map(decode)
            .collect()
    }

    pub async fn set(&self, app_id: u32, value: NewHold) -> Result<AppHold> {
        let mut tx = self.pool.begin().await.map_err(db_error)?;
        let revision = sqlx::query_scalar(
            "INSERT INTO app_holds (app_id, reason, expires, setter, set_at, gate_crash_restarts)
             SELECT id, ?, ?, ?, ?, ? FROM apps WHERE id = ? AND parent_id IS NULL
             ON CONFLICT (app_id) DO UPDATE SET
                 reason = excluded.reason, expires = excluded.expires, setter = excluded.setter,
                 set_at = excluded.set_at, gate_crash_restarts = excluded.gate_crash_restarts,
                 revision = excluded.revision
             RETURNING revision",
        )
        .bind(&value.reason)
        .bind(value.expires.map(|at| at.to_rfc3339()))
        .bind(&value.setter)
        .bind(value.set_at.to_rfc3339())
        .bind(value.gate_crash_restarts)
        .bind(i64::from(app_id))
        .fetch_optional(&mut *tx)
        .await
        .map_err(db_error)?
        .ok_or_else(|| Error::AppNotFound(app_id.to_string()))?;
        tx.commit().await.map_err(db_error)?;
        Ok(AppHold {
            app_id,
            revision,
            value,
        })
    }

    pub async fn clear(&self, app_id: u32, revision: &str) -> Result<bool> {
        sqlx::query("DELETE FROM app_holds WHERE app_id = ? AND revision = ?")
            .bind(i64::from(app_id))
            .bind(revision)
            .execute(&self.pool)
            .await
            .map(|result| result.rows_affected() == 1)
            .map_err(db_error)
    }
}

fn decode(row: &SqliteRow) -> Result<AppHold> {
    let date = |text: String| text.parse::<DateTime<Utc>>().map_err(db_error);
    let app_id = row.try_get::<i64, _>("app_id").map_err(db_error)?;
    let expires: Option<String> = row.try_get("expires").map_err(db_error)?;
    Ok(AppHold {
        app_id: app_id.try_into().map_err(db_error)?,
        revision: row.try_get("revision").map_err(db_error)?,
        value: NewHold {
            reason: row.try_get("reason").map_err(db_error)?,
            expires: expires.map(date).transpose()?,
            setter: row.try_get("setter").map_err(db_error)?,
            set_at: date(row.try_get("set_at").map_err(db_error)?)?,
            gate_crash_restarts: row.try_get("gate_crash_restarts").map_err(db_error)?,
        },
    })
}

fn db_error(error: impl std::fmt::Display) -> Error {
    Error::DbError(format!("app holds: {error}"))
}
