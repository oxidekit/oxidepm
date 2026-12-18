#![forbid(unsafe_code)]

//! OxidePM Database - SQLite persistence layer

pub mod adapters;
pub mod approvals;
pub mod apps;
pub mod holds;
pub mod migrate;
pub mod schema;

use oxidepm_core::constants::LEGACY_DB_FILE;
use oxidepm_core::{Error, Result};
use sqlx::sqlite::{
    SqliteConnectOptions, SqliteJournalMode, SqlitePool, SqlitePoolOptions, SqliteSynchronous,
};
use std::fs::File;
use std::io::{self, Read};
use std::path::Path;
use std::time::Duration;
use tracing::{info, warn};

pub use adapters::{AdapterRepository, AdapterRow, PlanRow};
pub use apps::{AppLogSubscriptions, AppRecord, AppsRepository};
pub use holds::{AppHold, HoldsRepository, NewHold};
pub use migrate::{Migration, Migrator};
pub use oxidepm_core::Desired;

/// Database connection and operations
pub struct Database {
    pool: SqlitePool,
}

impl Database {
    /// Open (creating if needed) the database at `path` with the current schema.
    pub async fn new(path: &Path) -> Result<Self> {
        Self::open(path, schema::MIGRATIONS).await
    }

    /// Open the database at `path` and migrate it with `migrations`.
    ///
    /// An existing file must have a SQLite header. A missing file is initialized.
    /// Refuses (`Error::StateIncompatible`) a home that only has the database of an
    /// older OxidePM, a file from a newer one, and a file that is not ours.
    pub async fn open(path: &Path, migrations: &[Migration]) -> Result<Self> {
        Self::open_inner(path, migrations, true).await
    }

    /// Open (creating if needed) the adapter database at `path` with its own migrations.
    /// Uses the same file mode, migration and backup handling as [`Database::open`].
    pub async fn open_adapters(path: &Path) -> Result<Self> {
        Self::open_inner(path, schema::ADAPTERS_MIGRATIONS, false).await
    }

    async fn open_inner(
        path: &Path,
        migrations: &[Migration],
        state_database: bool,
    ) -> Result<Self> {
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            create_private_dir(parent)?;
        }
        if state_database {
            check_legacy_file(path)?;
        }
        if !path.try_exists()? {
            let parent = path
                .parent()
                .filter(|p| !p.as_os_str().is_empty())
                .unwrap_or(Path::new("."));
            // SQLite can leave WAL sidecars at the staging path after the pool closes.
            let staging_dir = tempfile::tempdir_in(parent)?;
            let staged = tempfile::NamedTempFile::new_in(staging_dir.path())?;
            let pool = connect(staged.path()).await?;
            let result = async {
                Migrator::new(migrations).run(&pool, staged.path()).await?;
                migrate::checkpoint(&pool).await
            }
            .await;
            pool.close().await;
            result?;

            match staged.persist_noclobber(path) {
                Ok(_) => {}
                // Another opener published its initialized database first.
                Err(e) if e.error.kind() == io::ErrorKind::AlreadyExists => {}
                Err(e) => return Err(e.error.into()),
            }
        }

        prepare_database_file(path, state_database)?;
        let pool = connect(path).await?;
        if let Err(e) = Migrator::new(migrations).run(&pool, path).await {
            pool.close().await;
            return Err(e);
        }

        info!("Database initialized at {}", path.display());
        Ok(Self { pool })
    }

    /// Get the connection pool
    pub fn pool(&self) -> &SqlitePool {
        &self.pool
    }

    /// Get apps repository
    pub fn apps(&self) -> AppsRepository {
        AppsRepository::new(self.pool.clone())
    }

    pub fn approvals(&self) -> approvals::ApprovalsRepository {
        approvals::ApprovalsRepository::new(self.pool.clone())
    }

    pub fn holds(&self) -> HoldsRepository {
        HoldsRepository::new(self.pool.clone())
    }

    /// Get the adapter repository (meaningful on a database opened with [`Database::open_adapters`])
    pub fn adapters(&self) -> AdapterRepository {
        AdapterRepository::new(self.pool.clone())
    }

    /// Fold the write-ahead log into the main file and close every connection, so the
    /// file alone is a complete copy of the state (what `oxidepm backup` copies).
    pub async fn close(&self) {
        if let Err(e) = migrate::checkpoint(&self.pool).await {
            warn!("WAL checkpoint on close failed: {}", e);
        }
        self.pool.close().await;
    }
}

async fn connect(path: &Path) -> Result<SqlitePool> {
    // No URL string: `?`, `#`, `%` and spaces in the path are fine.
    let options = SqliteConnectOptions::new()
        .filename(path)
        .journal_mode(SqliteJournalMode::Wal)
        .synchronous(SqliteSynchronous::Normal)
        .busy_timeout(Duration::from_secs(5))
        .foreign_keys(true);
    SqlitePoolOptions::new()
        .max_connections(5)
        .connect_with(options)
        .await
        .map_err(|e| Error::DbError(format!("cannot open database {}: {}", path.display(), e)))
}

/// `oxidepm.db` next to a missing `state.db` is a home of an older release: its
/// schema cannot be migrated, so say what to do instead of starting empty.
fn check_legacy_file(path: &Path) -> Result<()> {
    let legacy = path.with_file_name(LEGACY_DB_FILE);
    if legacy == path || !legacy.exists() {
        return Ok(());
    }
    if path.exists() {
        warn!(
            "ignoring {} left behind by an older OxidePM (the state is in {})",
            legacy.display(),
            path.display()
        );
        return Ok(());
    }
    Err(Error::StateIncompatible(format!(
        "found {} from an older OxidePM; it is not migrated (the new format stores the full \
         app spec). Move it aside (mv {} {}.old) and re-create your apps",
        legacy.display(),
        legacy.display(),
        legacy.display()
    )))
}

fn create_private_dir(dir: &Path) -> Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)
        .map_err(|e| Error::DbError(format!("cannot create {}: {}", dir.display(), e)))
}

/// Check the published database file header and restrict permissions before SQLite opens it.
fn prepare_database_file(path: &Path, state_database: bool) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let err = |e: io::Error| Error::DbError(format!("cannot prepare {}: {}", path.display(), e));
    let mut file = File::open(path).map_err(err)?;
    check_database_header(&mut file, path, state_database)?;
    let mode = file.metadata().map_err(err)?.permissions().mode() & 0o777;
    if mode & 0o077 != 0 {
        warn!(
            "{} had mode {:04o}; restricting it to 0600",
            path.display(),
            mode
        );
        file.set_permissions(std::fs::Permissions::from_mode(0o600))
            .map_err(err)?;
    }
    Ok(())
}

fn check_database_header(file: &mut File, path: &Path, state_database: bool) -> Result<()> {
    let mut header = [0; 16];
    match file.read_exact(&mut header) {
        Ok(()) if &header == b"SQLite format 3\0" => return Ok(()),
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => {}
        Err(e) => {
            return Err(Error::DbError(format!(
                "cannot read {}: {}",
                path.display(),
                e
            )));
        }
    }
    if state_database {
        Err(Error::DbError(format!(
            "{}: file is not a database (empty or missing SQLite header). Move it aside to start fresh \
             (from the data directory, run mv state.db state.db.broken). Move aside state.db-wal and \
             state.db-shm too if they exist. The next start creates an empty database. The startup \
             resurrect restores the apps in saved.json. Stopped apps stored only in the database are lost.",
            path.display()
        )))
    } else {
        Err(Error::DbError(format!(
            "{}: file is not a database (empty or missing SQLite header). Refusing to overwrite \
             existing adapter state; restore from a backup or move adapters.db (and any adapters.db-wal \
             / adapters.db-shm sidecars) aside after verifying your adapters.",
            path.display()
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[tokio::test]
    async fn a_failed_first_migration_removes_only_a_new_database() {
        let dir = tempdir().unwrap();
        let new = dir.path().join("new.db");
        let existing = dir.path().join("existing.db");
        std::fs::File::create(&existing).unwrap();
        let pool = connect(&existing).await.unwrap();
        sqlx::query("VACUUM").execute(&pool).await.unwrap();
        pool.close().await;
        let invalid = [Migration {
            version: 1,
            up: "INVALID STATEMENT",
        }];

        for path in [&new, &existing] {
            assert!(matches!(
                Database::open(path, &invalid).await,
                Err(Error::DbError(message)) if message.contains("migration to v1 failed")
            ));
        }
        assert!(!new.exists());
        assert!(existing.exists());
    }

    #[tokio::test]
    async fn test_database_creation() {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("test.db");

        let db = Database::new(&db_path).await.unwrap();
        assert!(db_path.exists());
        db.close().await;
    }

    #[tokio::test]
    async fn truncated_or_corrupt_adapters_db_is_refused() {
        let dir = tempdir().unwrap();
        let empty = dir.path().join("adapters.db");
        std::fs::File::create(&empty).unwrap();
        let err = match Database::open_adapters(&empty).await {
            Ok(_) => panic!("0-byte adapters.db must be refused"),
            Err(err) => err,
        };
        assert!(
            matches!(&err, Error::DbError(msg) if msg.contains("not a database")),
            "{err}"
        );
        assert_eq!(std::fs::metadata(&empty).unwrap().len(), 0);

        let garbage = dir.path().join("garbage-adapters.db");
        std::fs::write(&garbage, b"not sqlite bytes at all").unwrap();
        let err = match Database::open_adapters(&garbage).await {
            Ok(_) => panic!("corrupt adapters.db must be refused"),
            Err(err) => err,
        };
        assert!(
            matches!(&err, Error::DbError(msg) if msg.contains("not a database")),
            "{err}"
        );
    }
}
