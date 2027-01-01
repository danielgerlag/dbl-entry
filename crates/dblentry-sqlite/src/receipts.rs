use crate::SqliteStorage;
use dblentry_core::{
    receipts::{Claim, RequestLog},
    StorageError,
};
use rusqlite::{params, ErrorCode};

fn db(error: rusqlite::Error) -> StorageError {
    StorageError::DatabaseError(error.to_string())
}

impl RequestLog for SqliteStorage {
    fn claim(&self, key: &str, fingerprint: &str, now: i64) -> Result<Claim, StorageError> {
        let _session = self.session.lock();
        let conn = self.conn.lock().unwrap();
        if conn.is_autocommit() {
            return Err(StorageError::NoActiveTransaction);
        }
        // The first SQL statement in a keyed batch takes the writer lock.
        // Other processes can only see the reservation after it is complete.
        let inserted = conn.execute(
            "INSERT INTO dblentry_receipts (request_key, fingerprint, expires_at) VALUES (?1, ?2, 0)
             ON CONFLICT(request_key) DO UPDATE SET fingerprint=excluded.fingerprint, response=NULL, expires_at=0
             WHERE dblentry_receipts.expires_at <= ?3",
             params![key, fingerprint, now]);
        match inserted {
            Ok(1) => return Ok(Claim::New),
            Err(error)
                if matches!(
                    error.sqlite_error_code(),
                    Some(ErrorCode::DatabaseBusy | ErrorCode::DatabaseLocked)
                ) =>
            {
                return Ok(Claim::Busy)
            }
            Err(error) => return Err(db(error)),
            _ => {}
        }
        let (stored, response): (String, String) = conn
            .query_row(
                "SELECT fingerprint, response FROM dblentry_receipts WHERE request_key=?1",
                [key],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .map_err(db)?;
        Ok(if stored == fingerprint {
            Claim::Replay(response)
        } else {
            Claim::Conflict
        })
    }

    fn complete(&self, key: &str, response: &str, expires: i64) -> Result<(), StorageError> {
        let _session = self.session.lock();
        let conn = self.conn.lock().unwrap();
        if conn.is_autocommit() {
            return Err(StorageError::NoActiveTransaction);
        }
        let changed = conn.execute(
            "UPDATE dblentry_receipts SET response=?2, expires_at=?3 WHERE request_key=?1 AND response IS NULL",
            params![key,response,expires]).map_err(db)?;
        if changed != 1 {
            return Err(StorageError::DatabaseError(
                "missing idempotency claim".into(),
            ));
        }
        Ok(())
    }

    fn purge(&self, now: i64) -> Result<(), StorageError> {
        let _session = self.session.lock();
        self.conn
            .lock()
            .unwrap()
            .execute("DELETE FROM dblentry_receipts WHERE expires_at<=?1", [now])
            .map_err(db)?;
        Ok(())
    }
}
