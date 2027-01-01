use super::*;
use dblentry_core::{receipts::Claim, StorageBackend};

fn check_receipts(storage: &dyn StorageBackend) {
    let log = storage.request_log().unwrap();
    let key = uuid::Uuid::new_v4().to_string();
    assert!(log.claim(&key, "first", 10).is_err());
    assert!(log.complete(&key, "body", 20).is_err());

    let tx = storage.begin_transaction().unwrap();
    assert!(matches!(log.claim(&key, "first", 10).unwrap(), Claim::New));
    storage.create_entity(&key).unwrap();
    log.complete(&key, "body", 20).unwrap();
    storage.rollback_transaction(tx).unwrap();
    assert!(!storage.entity_exists(&key));

    let tx = storage.begin_transaction().unwrap();
    assert!(matches!(log.claim(&key, "first", 10).unwrap(), Claim::New));
    log.complete(&key, "body", 20).unwrap();
    assert!(log.complete(&key, "replacement", 25).is_err());
    storage.commit_transaction(tx).unwrap();

    log.purge(19).unwrap();
    let tx = storage.begin_transaction().unwrap();
    assert!(matches!(log.claim(&key,"first",19).unwrap(),Claim::Replay(body) if body=="body"));
    assert!(matches!(
        log.claim(&key, "second", 19).unwrap(),
        Claim::Conflict
    ));
    assert!(matches!(log.claim(&key, "second", 20).unwrap(), Claim::New));
    log.complete(&key, "next", 30).unwrap();
    storage.commit_transaction(tx).unwrap();

    log.purge(30).unwrap();
    let tx = storage.begin_transaction().unwrap();
    assert!(matches!(log.claim(&key, "first", 29).unwrap(), Claim::New));
    storage.rollback_transaction(tx).unwrap();
}

#[test]
fn sqlite_receipts_follow_commit_rollback_and_expiry() {
    check_receipts(&dblentry_sqlite::SqliteStorage::new(":memory:").unwrap());
}

#[test]
#[ignore]
fn postgres_receipts_follow_commit_rollback_and_expiry() {
    if postgres_available() {
        check_receipts(
            &dblentry_postgres::PostgresStorage::with_pool_size(&pg_connection_string(), 1)
                .unwrap(),
        );
    }
}
