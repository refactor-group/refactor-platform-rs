//! Persistence of Yjs document state.
//!
//! `Storage` is the abstract interface; `MemoryStorage` backs tests,
//! `PostgresStorage` backs runtime via `sqlx`.

use std::collections::{HashMap, HashSet};

use async_trait::async_trait;
use parking_lot::Mutex;
use sqlx::postgres::PgPoolOptions;
use sqlx::{AssertSqlSafe, PgPool, Row};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum StorageError {
    #[error("backend error: {0}")]
    Backend(String),
    #[error("not found")]
    NotFound,
    /// The document was deleted; it may not be loaded or written again.
    #[error("document deleted")]
    Deleted,
}

/// Blob persistence for a single named document.
#[async_trait]
pub trait Storage: Send + Sync + 'static {
    /// Load the persisted state for `name`, or `None` if absent. A deleted document is
    /// [`StorageError::Deleted`].
    async fn fetch(&self, name: &str) -> Result<Option<Vec<u8>>, StorageError>;

    /// Upsert the document's state bytes. Does nothing once the document is deleted, so a
    /// late save cannot bring it back.
    async fn store(&self, name: &str, state: &[u8]) -> Result<(), StorageError>;

    /// Wipe the state for `name` and mark it deleted for good; not-found is not an error.
    async fn delete(&self, name: &str) -> Result<(), StorageError>;

    /// Confirm the backend answers, for the readiness check.
    async fn ping(&self) -> Result<(), StorageError>;
}

/// In-memory storage backend for tests.
#[derive(Debug, Default)]
pub struct MemoryStorage {
    inner: Mutex<HashMap<String, Vec<u8>>>,
    deleted: Mutex<HashSet<String>>,
}

impl MemoryStorage {
    pub fn new() -> Self {
        Self::default()
    }
}

#[async_trait]
impl Storage for MemoryStorage {
    async fn fetch(&self, name: &str) -> Result<Option<Vec<u8>>, StorageError> {
        match self.deleted.lock().contains(name) {
            true => Err(StorageError::Deleted),
            false => Ok(self.inner.lock().get(name).cloned()),
        }
    }

    async fn store(&self, name: &str, state: &[u8]) -> Result<(), StorageError> {
        if !self.deleted.lock().contains(name) {
            self.inner.lock().insert(name.to_string(), state.to_vec());
        }
        Ok(())
    }

    async fn delete(&self, name: &str) -> Result<(), StorageError> {
        self.deleted.lock().insert(name.to_string());
        self.inner.lock().remove(name);
        Ok(())
    }

    async fn ping(&self) -> Result<(), StorageError> {
        Ok(())
    }
}

/// PostgreSQL storage backend writing to `<schema>.collab_documents`.
pub struct PostgresStorage {
    pool: PgPool,
    schema: String,
}

impl PostgresStorage {
    /// Connect with sqlx pool defaults, ensure the schema and table exist,
    /// return a ready instance.
    pub async fn connect(database_url: &str, schema: &str) -> Result<Self, StorageError> {
        validate_schema_ident(schema)?;

        let pool = PgPoolOptions::new()
            .connect(database_url)
            .await
            .map_err(|e| StorageError::Backend(e.to_string()))?;

        Self::bootstrap_schema_and_table(&pool, schema).await?;

        Ok(Self {
            pool,
            schema: schema.to_string(),
        })
    }

    /// Connect with explicit pool sizing, then bootstrap as in `connect`.
    pub async fn connect_with_pool(
        database_url: &str,
        schema: &str,
        max_connections: u32,
        min_connections: u32,
    ) -> Result<Self, StorageError> {
        validate_schema_ident(schema)?;

        let pool = PgPoolOptions::new()
            .max_connections(max_connections)
            .min_connections(min_connections)
            .connect(database_url)
            .await
            .map_err(|e| StorageError::Backend(e.to_string()))?;

        Self::bootstrap_schema_and_table(&pool, schema).await?;

        Ok(Self {
            pool,
            schema: schema.to_string(),
        })
    }

    /// Create the schema and `collab_documents` table if absent.
    async fn bootstrap_schema_and_table(pool: &PgPool, schema: &str) -> Result<(), StorageError> {
        let create_schema = format!("CREATE SCHEMA IF NOT EXISTS {schema}");
        run_bootstrap_ddl(pool, &create_schema).await?;

        let create_table = format!(
            "CREATE TABLE IF NOT EXISTS {schema}.collab_documents (\
                 name TEXT PRIMARY KEY, \
                 state BYTEA NOT NULL, \
                 updated_at TIMESTAMPTZ NOT NULL DEFAULT now(), \
                 deleted_at TIMESTAMPTZ\
             )"
        );
        run_bootstrap_ddl(pool, &create_table).await?;
        // A table created before deletes were kept lacks the column. Checked first, so a start
        // needs neither ownership nor the table lock once it is there.
        let has_deleted_at = sqlx::query(
            "SELECT 1 FROM information_schema.columns \
             WHERE table_schema = $1 AND table_name = 'collab_documents' \
             AND column_name = 'deleted_at'",
        )
        .bind(schema)
        .fetch_optional(pool)
        .await
        .map_err(|e| StorageError::Backend(e.to_string()))?
        .is_some();
        if !has_deleted_at {
            let add_deleted_at = format!(
                "ALTER TABLE {schema}.collab_documents ADD COLUMN IF NOT EXISTS deleted_at TIMESTAMPTZ"
            );
            run_bootstrap_ddl(pool, &add_deleted_at).await?;
        }
        Ok(())
    }
}

/// Run idempotent bootstrap DDL, absorbing the race when concurrent connects
/// both try to create the same schema or table. `IF NOT EXISTS` is not atomic
/// at the catalog level, so two sessions can still collide on the `pg_namespace`
/// or `pg_class` unique index; the lost-race SQLSTATEs (`23505`, `42P06`,
/// `42P07`) mean the object now exists, which is exactly what we want.
async fn run_bootstrap_ddl(pool: &PgPool, sql: &str) -> Result<(), StorageError> {
    // Safe: the only interpolated value is the schema, checked by `validate_schema_ident`.
    match sqlx::query(AssertSqlSafe(sql)).execute(pool).await {
        Ok(_) => Ok(()),
        Err(e) if is_concurrent_bootstrap_race(&e) => Ok(()),
        Err(e) => Err(StorageError::Backend(e.to_string())),
    }
}

fn is_concurrent_bootstrap_race(e: &sqlx::Error) -> bool {
    e.as_database_error()
        .and_then(|d| d.code())
        .is_some_and(|c| matches!(c.as_ref(), "23505" | "42P06" | "42P07"))
}

/// Reject schema names that aren't `[A-Za-z_][A-Za-z0-9_]*`. DDL can't bind
/// identifiers, so this guards SQL injection through a misconfigured schema.
fn validate_schema_ident(schema: &str) -> Result<(), StorageError> {
    let mut chars = schema.chars();
    let valid = chars
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_');
    valid
        .then_some(())
        .ok_or_else(|| StorageError::Backend(format!("invalid schema identifier: {schema}")))
}

#[async_trait]
impl Storage for PostgresStorage {
    async fn fetch(&self, name: &str) -> Result<Option<Vec<u8>>, StorageError> {
        let sql = format!(
            "SELECT state, deleted_at IS NOT NULL AS deleted \
             FROM {}.collab_documents WHERE name = $1",
            self.schema
        );
        let Some(row) = sqlx::query(AssertSqlSafe(sql))
            .bind(name)
            .fetch_optional(&self.pool)
            .await
            .map_err(|e| StorageError::Backend(e.to_string()))?
        else {
            return Ok(None);
        };
        let read = |e: sqlx::Error| StorageError::Backend(e.to_string());
        match row.try_get::<bool, _>("deleted").map_err(read)? {
            true => Err(StorageError::Deleted),
            false => row.try_get::<Vec<u8>, _>("state").map(Some).map_err(read),
        }
    }

    async fn store(&self, name: &str, state: &[u8]) -> Result<(), StorageError> {
        let sql = format!(
            "INSERT INTO {}.collab_documents (name, state) VALUES ($1, $2) \
             ON CONFLICT (name) DO UPDATE SET state = EXCLUDED.state, updated_at = now() \
             WHERE collab_documents.deleted_at IS NULL",
            self.schema
        );
        sqlx::query(AssertSqlSafe(sql))
            .bind(name)
            .bind(state)
            .execute(&self.pool)
            .await
            .map_err(|e| StorageError::Backend(e.to_string()))?;
        Ok(())
    }

    async fn delete(&self, name: &str) -> Result<(), StorageError> {
        // The row stays, emptied, as the mark that refuses later loads and saves.
        let sql = format!(
            "INSERT INTO {}.collab_documents (name, state, deleted_at) VALUES ($1, '', now()) \
             ON CONFLICT (name) DO UPDATE \
             SET state = '', deleted_at = now(), updated_at = now()",
            self.schema
        );
        sqlx::query(AssertSqlSafe(sql))
            .bind(name)
            .execute(&self.pool)
            .await
            .map_err(|e| StorageError::Backend(e.to_string()))?;
        Ok(())
    }

    async fn ping(&self) -> Result<(), StorageError> {
        sqlx::query("SELECT 1")
            .execute(&self.pool)
            .await
            .map_err(|e| StorageError::Backend(e.to_string()))?;
        Ok(())
    }
}
