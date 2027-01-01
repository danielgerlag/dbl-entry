//! The synchronous postgres driver runs its own Tokio runtime, even on drop.
//! Keep that runtime outside the caller's async execution context.
use postgres::{types::ToSql, Error, NoTls, Row};
use tokio::runtime::{Handle, RuntimeFlavor};

fn blocking<T: Send>(op: impl FnOnce() -> T + Send) -> T {
    match Handle::try_current() {
        Err(error) if error.is_missing_context() => op(),
        Ok(handle) if handle.runtime_flavor() == RuntimeFlavor::MultiThread => {
            tokio::task::block_in_place(op)
        }
        // A single-thread runtime or destroyed Tokio thread-local context
        // (abandoned pooled transaction) requires a fresh worker.
        _ => std::thread::scope(|scope| scope.spawn(op).join().unwrap()),
    }
}

pub struct Client(Option<postgres::Client>);

impl Client {
    pub fn connect(url: &str) -> Result<Self, Error> {
        blocking(|| postgres::Client::connect(url, NoTls)).map(|client| Self(Some(client)))
    }

    pub fn is_closed(&mut self) -> bool {
        self.inner().is_closed()
    }

    fn inner(&mut self) -> &mut postgres::Client {
        self.0.as_mut().expect("client is only taken on drop")
    }

    pub fn execute(&mut self, sql: &str, args: &[&(dyn ToSql + Sync)]) -> Result<u64, Error> {
        blocking(|| self.inner().execute(sql, args))
    }

    pub fn batch_execute(&mut self, sql: &str) -> Result<(), Error> {
        blocking(|| self.inner().batch_execute(sql))
    }

    pub fn query(&mut self, sql: &str, args: &[&(dyn ToSql + Sync)]) -> Result<Vec<Row>, Error> {
        blocking(|| self.inner().query(sql, args))
    }

    pub fn query_one(&mut self, sql: &str, args: &[&(dyn ToSql + Sync)]) -> Result<Row, Error> {
        blocking(|| self.inner().query_one(sql, args))
    }

    pub fn query_opt(
        &mut self,
        sql: &str,
        args: &[&(dyn ToSql + Sync)],
    ) -> Result<Option<Row>, Error> {
        blocking(|| self.inner().query_opt(sql, args))
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        let client = self.0.take();
        blocking(move || drop(client));
    }
}
