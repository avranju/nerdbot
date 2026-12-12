//! SQLite database connection, schema, and migration.

use std::fs::{DirBuilder, OpenOptions, Permissions};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::PathBuf;

fn private_database(path: &std::path::Path) -> std::io::Result<()> {
    if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
        DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
    }
    for suffix in ["", "-wal", "-shm", "-journal"] {
        let mut file = path.as_os_str().to_owned();
        file.push(suffix);
        let opened = OpenOptions::new()
            .write(true)
            .create(suffix.is_empty())
            .mode(0o600)
            .custom_flags(
                (rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::NONBLOCK).bits() as i32,
            )
            .open(file);
        match opened {
            Ok(f) => {
                let meta = f.metadata()?;
                if !meta.is_file()
                    || meta.nlink() != 1
                    || meta.uid() != rustix::process::geteuid().as_raw()
                {
                    return Err(std::io::Error::other(
                        "database must be an owned regular file",
                    ));
                }
                f.set_permissions(Permissions::from_mode(0o600))?;
            }
            Err(e) if !suffix.is_empty() && e.kind() == std::io::ErrorKind::NotFound => (),
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

use sqlx::SqlitePool;
use sqlx::sqlite::SqliteConnectOptions;
use tracing::info;

use crate::error::AgentError;

/// SQLite database with connection pool.
pub struct Database {
    pool: SqlitePool,
}

impl Database {
    /// Create a new database handle and connect.
    pub async fn new(path: PathBuf) -> Result<Self, AgentError> {
        let options = if path == std::path::Path::new(":memory:") {
            "sqlite::memory:"
                .parse::<SqliteConnectOptions>()
                .map_err(|e| AgentError::Storage(e.to_string()))?
        } else {
            private_database(&path)
                .map_err(|e| AgentError::Storage(format!("Cannot secure SQLite files: {e}")))?;
            SqliteConnectOptions::new().filename(&path)
        }
        .foreign_keys(true);

        let pool = SqlitePool::connect_with(options)
            .await
            .map_err(|e| AgentError::Storage(format!("Failed to connect to database: {e}")))?;

        let version = sqlx::query_scalar::<_, String>("SELECT sqlite_version()")
            .fetch_one(&pool)
            .await
            .map_err(|e| AgentError::Storage(e.to_string()))?;
        if version
            .split('.')
            .take(2)
            .filter_map(|s| s.parse::<u32>().ok())
            .collect::<Vec<_>>()
            .as_slice()
            < &[3, 54]
        {
            return Err(AgentError::Storage("SQLite >= 3.54 required".into()));
        }
        info!(sqlite_version=%version, db_path = %path.display(), "connected to SQLite database");
        Ok(Self { pool })
    }

    /// Initialize the database by running all pending migrations.
    ///
    /// Migrations are idempotent — already-applied migrations are skipped.
    pub async fn init(&self) -> Result<(), AgentError> {
        sqlx::migrate!("./migrations")
            .run(&self.pool)
            .await
            .map_err(|e| AgentError::Storage(format!("Failed to run migrations: {e}")))?;

        info!("database initialized via migrations");
        Ok(())
    }

    /// Get the underlying connection pool.
    pub fn pool(&self) -> &SqlitePool {
        &self.pool
    }
}
