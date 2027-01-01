//! One checkout per synchronous transaction, including its savepoints.
//! StatementExecutor runs a whole script on one blocking worker. Standalone
//! calls outside a transaction return their checkout as soon as they finish.
use crate::client::Client;
use dblentry_core::{transactions::SqlTransactions, StorageError, TransactionId};
use r2d2::{ManageConnection, Pool, PooledConnection};
use std::{
    cell::RefCell,
    collections::HashMap,
    ops::{Deref, DerefMut},
    rc::Rc,
    time::Duration,
};
use uuid::Uuid;

pub(super) struct Manager(String);
pub(super) struct Session {
    client: Client,
    transactions: SqlTransactions,
}

impl Deref for Session {
    type Target = Client;
    fn deref(&self) -> &Client {
        &self.client
    }
}
impl DerefMut for Session {
    fn deref_mut(&mut self) -> &mut Client {
        &mut self.client
    }
}

impl ManageConnection for Manager {
    type Connection = Session;
    type Error = postgres::Error;
    fn connect(&self) -> Result<Session, Self::Error> {
        Ok(Session {
            client: Client::connect(&self.0)?,
            transactions: SqlTransactions::default(),
        })
    }
    fn is_valid(&self, session: &mut Session) -> Result<(), Self::Error> {
        session.batch_execute("SELECT 1")
    }
    fn has_broken(&self, session: &mut Session) -> bool {
        // Never recycle a connection abandoned by a worker mid-transaction.
        session.transactions.is_active() || session.client.is_closed()
    }
}

type Checkout = Rc<RefCell<PooledConnection<Manager>>>;

thread_local! {
    static ACTIVE: RefCell<HashMap<Uuid, Checkout>> = RefCell::new(HashMap::new());
}

pub(super) struct Connections {
    id: Uuid,
    pool: Pool<Manager>,
}

fn database_error(error: impl std::fmt::Display) -> StorageError {
    StorageError::DatabaseError(error.to_string())
}

impl Connections {
    pub fn new(url: &str, size: u32) -> Result<Self, StorageError> {
        if size == 0 {
            return Err(StorageError::Other(
                "postgres_pool_size must be positive".into(),
            ));
        }
        let pool = Pool::builder()
            .max_size(size)
            // A discarded session must wake waiters even in a one-slot pool.
            // r2d2 only replaces broken connections up to this idle floor.
            .min_idle(Some(1))
            .connection_timeout(Duration::from_secs(10))
            .build(Manager(url.to_owned()))
            .map_err(database_error)?;
        Ok(Self {
            id: Uuid::new_v4(),
            pool,
        })
    }

    pub fn pinned(&self) -> Option<Checkout> {
        ACTIVE.with_borrow(|active| active.get(&self.id).cloned())
    }

    pub fn is_current(&self, id: TransactionId) -> bool {
        self.pinned()
            .is_some_and(|session| session.borrow().transactions.is_current(id))
    }

    pub fn checkout(&self) -> Result<Checkout, StorageError> {
        if let Some(session) = self.pinned() {
            return Ok(session);
        }
        let connection = self.pool.get().map_err(database_error)?;
        tracing::trace!("Checked out PostgreSQL connection");
        Ok(Rc::new(RefCell::new(connection)))
    }

    pub fn begin(&self) -> Result<TransactionId, StorageError> {
        let session = self.checkout()?;
        let id = {
            let Session {
                client,
                transactions,
            } = &mut **session.borrow_mut();
            transactions.begin(|sql| client.batch_execute(sql).map_err(database_error))?
        };
        ACTIVE.with_borrow_mut(|active| active.insert(self.id, session));
        Ok(id)
    }

    pub fn finish(&self, id: TransactionId, commit: bool) -> Result<(), StorageError> {
        let session = self.pinned().ok_or(StorageError::NoActiveTransaction)?;
        let mut connection = session.borrow_mut();
        let Session {
            client,
            transactions,
        } = &mut **connection;
        let result = transactions.finish(id, commit, |sql| {
            // PostgreSQL accepts COMMIT on an aborted transaction and
            // silently performs ROLLBACK. A preceding statement in the
            // same round trip reports the failure and prevents that COMMIT.
            let sql = if sql == "COMMIT" {
                "SELECT 1; COMMIT"
            } else {
                sql
            };
            client.batch_execute(sql).map_err(database_error)
        });
        if !transactions.is_active() || matches!(result, Err(StorageError::DatabaseError(_))) {
            // The pool discards the still-active connection if a boundary failed.
            ACTIVE.with_borrow_mut(|active| active.remove(&self.id));
        }
        result
    }
}

// Release any unfinished low-level transaction on this thread when the store
// goes away. Other workers release their thread-local handles on exit.
impl Drop for Connections {
    fn drop(&mut self) {
        let _ = ACTIVE.try_with(|active| active.borrow_mut().remove(&self.id));
    }
}
