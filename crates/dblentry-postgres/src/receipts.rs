use crate::PostgresStorage;
use dblentry_core::{
    receipts::{Claim, RequestLog},
    StorageError,
};

fn db(error: postgres::Error) -> StorageError {
    StorageError::DatabaseError(error.to_string())
}

impl RequestLog for PostgresStorage {
    fn claim(&self, key: &str, fingerprint: &str, now: i64) -> Result<Claim, StorageError> {
        let conn = self
            .pool
            .pinned()
            .ok_or(StorageError::NoActiveTransaction)?;
        let mut client = conn.borrow_mut();
        // A unique insert waits for any other server's transaction. If that
        // server rolls back we can safely execute, otherwise replay its receipt.
        let inserted = client.execute(
            "INSERT INTO dblentry_receipts (request_key, fingerprint, expires_at) VALUES ($1, $2, 0)
             ON CONFLICT(request_key) DO UPDATE SET fingerprint=excluded.fingerprint, response=NULL, expires_at=0
             WHERE dblentry_receipts.expires_at <= $3",
             &[&key,&fingerprint,&now]);
        match inserted {
            Ok(1) => return Ok(Claim::New),
            // Concurrent keyed read-only requests can use different snapshots.
            Err(e) if e.code() == Some(&postgres::error::SqlState::T_R_SERIALIZATION_FAILURE) => {
                return Ok(Claim::Busy)
            }
            Err(e) => return Err(db(e)),
            _ => {}
        }
        let row = client
            .query_one(
                "SELECT fingerprint, response FROM dblentry_receipts WHERE request_key=$1",
                &[&key],
            )
            .map_err(db)?;
        Ok(if row.get::<_, &str>(0) == fingerprint {
            Claim::Replay(row.try_get(1).map_err(db)?)
        } else {
            Claim::Conflict
        })
    }

    fn complete(&self, key: &str, response: &str, expires: i64) -> Result<(), StorageError> {
        let conn = self
            .pool
            .pinned()
            .ok_or(StorageError::NoActiveTransaction)?;
        let changed = conn.borrow_mut().execute(
            "UPDATE dblentry_receipts SET response=$2, expires_at=$3 WHERE request_key=$1 AND response IS NULL",
            &[&key,&response,&expires]).map_err(db)?;
        if changed != 1 {
            return Err(StorageError::DatabaseError(
                "missing idempotency claim".into(),
            ));
        }
        Ok(())
    }

    fn purge(&self, now: i64) -> Result<(), StorageError> {
        let conn = self.pool.checkout()?;
        conn.borrow_mut()
            .execute(
                "DELETE FROM dblentry_receipts WHERE expires_at<=$1",
                &[&now],
            )
            .map_err(db)?;
        Ok(())
    }
}
