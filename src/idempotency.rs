use crate::statement_executor::TransactionOutcome::{Commit, Rollback};
use crate::{
    ast::Statement,
    auth::CallerScope,
    evaluator::EvaluationError,
    statement_executor::{ExecutionContext, ExecutionResult, StatementExecutor},
};
use dblentry_core::receipts::Claim;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::sync::RwLock;
use std::time::{Duration, Instant};
use time::OffsetDateTime;

/// Sentinel value used to mark an in-flight request (TOCTOU prevention).
const PENDING_STATUS: u16 = 0;

pub enum IdempotencyCheck {
    /// Key was found with a completed response — return it.
    Cached(Value, u16),
    /// Key is already being processed by another request.
    InFlight,
    /// Key was not found — caller should proceed and call `set()` when done.
    Proceed,
}

pub struct IdempotencyStore {
    entries: RwLock<HashMap<String, CachedEntry>>,
    ttl: Duration,
}

struct CachedEntry {
    response: Value,
    status_code: u16,
    created_at: Instant,
}

impl IdempotencyStore {
    pub fn new(ttl_seconds: u64) -> Self {
        Self {
            entries: RwLock::new(HashMap::new()),
            ttl: Duration::from_secs(ttl_seconds),
        }
    }

    /// Atomically check for a cached result or claim the key.
    /// Returns `Cached` if a completed response exists, `InFlight` if another
    /// request is processing this key, or `Proceed` if the caller should execute.
    pub fn check_or_claim(&self, key: &str) -> IdempotencyCheck {
        let mut entries = self.entries.write().unwrap();
        if let Some(entry) = entries.get(key) {
            if entry.status_code == PENDING_STATUS {
                return IdempotencyCheck::InFlight;
            }
            if entry.created_at.elapsed() < self.ttl {
                return IdempotencyCheck::Cached(entry.response.clone(), entry.status_code);
            }
            // Expired — fall through and reclaim
        }
        // Insert pending marker atomically
        entries.insert(
            key.to_string(),
            CachedEntry {
                response: Value::Null,
                status_code: PENDING_STATUS,
                created_at: Instant::now(),
            },
        );
        IdempotencyCheck::Proceed
    }

    pub fn get(&self, key: &str) -> Option<(Value, u16)> {
        let entries = self.entries.read().unwrap();
        entries.get(key).and_then(|entry| {
            if entry.created_at.elapsed() < self.ttl && entry.status_code != PENDING_STATUS {
                Some((entry.response.clone(), entry.status_code))
            } else {
                None
            }
        })
    }

    pub fn set(&self, key: String, response: Value, status_code: u16) {
        let mut entries = self.entries.write().unwrap();
        entries.insert(
            key,
            CachedEntry {
                response,
                status_code,
                created_at: Instant::now(),
            },
        );
    }

    pub fn cleanup_expired(&self) {
        let mut entries = self.entries.write().unwrap();
        entries.retain(|_, entry| {
            entry.status_code == PENDING_STATUS || entry.created_at.elapsed() < self.ttl
        });
    }
}

pub(crate) enum Outcome {
    New(Value),
    Replay(Value),
    Conflict,
    Busy,
}

pub(crate) struct RequestKey {
    id: String,
    fingerprint: String,
}

impl RequestKey {
    pub fn new(scope: &CallerScope, key: &str, body: &str, structured: bool) -> Self {
        Self::tagged(scope, key, body, structured as u8)
    }

    // 0 and 1 preserve existing text and JSON script receipts. Distinct tags
    // prevent a receipt from ever being decoded as a different response type.
    pub fn tagged(scope: &CallerScope, key: &str, body: &str, tag: u8) -> Self {
        let id = Sha256::new()
            .chain_update(scope.0)
            .chain_update(key)
            .finalize();
        let fingerprint = Sha256::new()
            .chain_update([tag])
            .chain_update(body)
            .finalize();
        Self {
            id: format!("{id:x}"),
            fingerprint: format!("{fingerprint:x}"),
        }
    }
}

// Keep the guard on the blocking worker. Even if the HTTP client disconnects,
// an active operation keeps its reservation until commit or rollback.
struct Pending<'a> {
    store: &'a IdempotencyStore,
    key: &'a str,
    completed: bool,
}

impl Drop for Pending<'_> {
    fn drop(&mut self) {
        if !self.completed {
            self.store.entries.write().unwrap().remove(self.key);
        }
    }
}

impl IdempotencyStore {
    pub(crate) fn execute(
        &self,
        exec: &StatementExecutor,
        context: &mut ExecutionContext,
        statements: &[Statement],
        key: &RequestKey,
        render: impl FnOnce(&[ExecutionResult]) -> Result<Value, EvaluationError>,
    ) -> Result<Outcome, EvaluationError> {
        self.execute_operation(exec, context, statements, key, |ctx| {
            render(&exec.run_statements(ctx, statements)?)
        })
    }

    pub(crate) fn execute_operation(
        &self,
        exec: &StatementExecutor,
        context: &mut ExecutionContext,
        statements: &[Statement],
        key: &RequestKey,
        run: impl FnOnce(&mut ExecutionContext) -> Result<Value, EvaluationError>,
    ) -> Result<Outcome, EvaluationError> {
        match self.check_or_claim(&key.id) {
            IdempotencyCheck::Cached(mut value, _) => {
                return Ok(if value["fingerprint"] == key.fingerprint {
                    Outcome::Replay(value["body"].take())
                } else {
                    Outcome::Conflict
                })
            }
            IdempotencyCheck::InFlight => return Ok(Outcome::Busy),
            IdempotencyCheck::Proceed => {}
        }
        let mut pending = Pending {
            store: self,
            key: &key.id,
            completed: false,
        };
        let mut durable = false;
        let outcome = exec.transaction(context, statements, |storage, ctx| {
            let log = storage.request_log();
            durable = log.is_some();
            if let Some(log) = log {
                match log.claim(
                    &key.id,
                    &key.fingerprint,
                    OffsetDateTime::now_utc().unix_timestamp(),
                )? {
                    Claim::Replay(body) => {
                        return serde_json::from_str(&body)
                            .map(|body| Rollback(Outcome::Replay(body)))
                            .map_err(|_| {
                                EvaluationError::Internal(
                                    "Invalid stored idempotency receipt".into(),
                                )
                            })
                    }
                    Claim::Conflict => return Ok(Rollback(Outcome::Conflict)),
                    Claim::Busy => return Ok(Rollback(Outcome::Busy)),
                    Claim::New => {}
                }
            }
            let value = run(ctx)?;
            if let Some(log) = log {
                let expires = OffsetDateTime::now_utc()
                    .unix_timestamp()
                    .saturating_add(self.ttl.as_secs().try_into().unwrap_or(i64::MAX));
                log.complete(&key.id, &value.to_string(), expires)?;
            }
            Ok(Commit(Outcome::New(value)))
        })?;
        // SQL stores remain authoritative across replicas and restarts.
        if !durable {
            if let Outcome::New(body) = &outcome {
                self.set(
                    key.id.clone(),
                    serde_json::json!({"fingerprint":key.fingerprint,"body":body}),
                    200,
                );
                pending.completed = true;
            }
        }
        Ok(outcome)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cleanup_preserves_in_flight_keys_until_worker_finishes() {
        let store = IdempotencyStore::new(0);
        assert!(matches!(
            store.check_or_claim("key"),
            IdempotencyCheck::Proceed
        ));
        let pending = Pending {
            store: &store,
            key: "key",
            completed: false,
        };
        store.cleanup_expired();
        assert!(matches!(
            store.check_or_claim("key"),
            IdempotencyCheck::InFlight
        ));
        drop(pending);
        assert!(matches!(
            store.check_or_claim("key"),
            IdempotencyCheck::Proceed
        ));
    }

    #[test]
    fn test_store_and_retrieve() {
        let store = IdempotencyStore::new(3600);
        let response = serde_json::json!({"success": true, "results": []});
        store.set("key1".to_string(), response.clone(), 200);

        let result = store.get("key1");
        assert!(result.is_some());
        let (cached_resp, status) = result.unwrap();
        assert_eq!(status, 200);
        assert_eq!(cached_resp, response);
    }

    #[test]
    fn test_missing_key_returns_none() {
        let store = IdempotencyStore::new(3600);
        assert!(store.get("nonexistent").is_none());
    }

    #[test]
    fn test_expired_entry_returns_none() {
        let store = IdempotencyStore::new(0);
        let response = serde_json::json!({"success": true});
        store.set("key1".to_string(), response, 200);
        std::thread::sleep(std::time::Duration::from_millis(10));
        assert!(store.get("key1").is_none());
    }

    #[test]
    fn test_cleanup_removes_expired() {
        let store = IdempotencyStore::new(0);
        store.set("a".to_string(), serde_json::json!({}), 200);
        store.set("b".to_string(), serde_json::json!({}), 200);
        std::thread::sleep(std::time::Duration::from_millis(10));
        store.cleanup_expired();

        let entries = store.entries.read().unwrap();
        assert!(entries.is_empty());
    }

    #[test]
    fn test_overwrite_key() {
        let store = IdempotencyStore::new(3600);
        store.set("key1".to_string(), serde_json::json!({"v": 1}), 200);
        store.set("key1".to_string(), serde_json::json!({"v": 2}), 201);

        let (resp, status) = store.get("key1").unwrap();
        assert_eq!(status, 201);
        assert_eq!(resp["v"], 2);
    }

    #[test]
    fn test_non_expired_entry_survives_cleanup() {
        let store = IdempotencyStore::new(3600);
        store.set("keep".to_string(), serde_json::json!({"alive": true}), 200);
        store.cleanup_expired();

        assert!(store.get("keep").is_some());
    }
}
