//! SQLite database connection, schema, and migration.

use std::path::PathBuf;
use std::str::FromStr;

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
        let options = SqliteConnectOptions::from_str(&format!("sqlite://{}", path.display()))
            .map_err(|e| AgentError::Storage(format!("Failed to parse connection options: {e}")))?
            .create_if_missing(true)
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
