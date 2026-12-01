//! A deleted document stays deleted in `PostgresStorage`.
//!
//! Ignored by default. Run with a reachable Postgres:
//!   DATABASE_URL=postgres://refactor:password@localhost:5432/refactor \
//!     cargo test -p docs-collab-server --test storage_pg_delete -- --ignored

use std::time::{SystemTime, UNIX_EPOCH};

use docs_collab_server::storage::StorageError;
use docs_collab_server::{PostgresStorage, Storage};

const TEST_SCHEMA: &str = "docs_collab_test";

async fn storage() -> PostgresStorage {
    let url = std::env::var("DATABASE_URL").expect("DATABASE_URL must be set");
    PostgresStorage::connect(&url, TEST_SCHEMA)
        .await
        .expect("connect to test Postgres")
}

fn name(prefix: &str) -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("time runs forward")
        .as_nanos();
    format!("{prefix}-{nanos}")
}

#[ignore]
#[tokio::test]
async fn a_deleted_document_refuses_loads_and_ignores_saves() {
    let s = storage().await;
    let doc = name("deleted");
    s.store(&doc, b"notes").await.expect("store");

    s.delete(&doc).await.expect("delete");
    s.store(&doc, b"saved late")
        .await
        .expect("a late save is not an error");

    assert!(matches!(s.fetch(&doc).await, Err(StorageError::Deleted)));
}

#[ignore]
#[tokio::test]
async fn deleting_a_document_never_stored_still_marks_it_deleted() {
    let s = storage().await;
    let doc = name("never-stored");

    s.delete(&doc).await.expect("delete");
    s.store(&doc, b"first save").await.expect("store");

    assert!(matches!(s.fetch(&doc).await, Err(StorageError::Deleted)));
}
