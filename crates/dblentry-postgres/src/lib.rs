mod receipts;
use dblentry_core::decimal::SplitRatio;
use dblentry_core::decimal::{add_amount, decimal_value};
mod pool;
use std::{
    collections::{BTreeMap, HashSet},
    ops::Bound,
    str::FromStr,
    sync::Arc,
};

mod client;
use client::Client;
use rust_decimal::Decimal;
use time::{Date, Month, OffsetDateTime};
use uuid::Uuid;

use dblentry_core::storage::AccrualMovements;
use dblentry_core::{
    AccountExpression, AccountType, CostMethod, CreateJournalCommand, CreateRateCommand, DataValue,
    LedgerEntryCommand, LotItem, SetRateCommand, StatementTxn, StorageBackend, StorageError,
    TransactionId,
};

pub const DEFAULT_POOL_SIZE: u32 = 8;

pub struct PostgresStorage {
    pool: pool::Connections,
}

// Release the pinned session even if a low-level operation unwinds and
// the same worker subsequently handles another request.
struct TransactionGuard<'a> {
    storage: &'a PostgresStorage,
    active: Option<TransactionId>,
}

impl<'a> TransactionGuard<'a> {
    fn begin(storage: &'a PostgresStorage) -> Result<Self, StorageError> {
        Ok(Self {
            storage,
            active: Some(storage.begin_transaction()?),
        })
    }

    fn commit(mut self) -> Result<(), StorageError> {
        self.storage
            .commit_transaction(self.active.expect("active transaction"))?;
        self.active = None;
        Ok(())
    }
}

impl Drop for TransactionGuard<'_> {
    fn drop(&mut self) {
        if let Some(id) = self.active.take() {
            if let Err(error) = self.storage.rollback_transaction(id) {
                tracing::error!(%error, "Failed to roll back PostgreSQL transaction");
            }
        }
    }
}

impl PostgresStorage {
    pub fn new(connection_string: &str) -> Result<Self, StorageError> {
        Self::with_pool_size(connection_string, DEFAULT_POOL_SIZE)
    }

    pub fn with_pool_size(url: &str, size: u32) -> Result<Self, StorageError> {
        let storage = Self {
            pool: pool::Connections::new(url, size)?,
        };
        storage.init_schema()?;
        Ok(storage)
    }

    // A direct storage call may not have an enclosing script. Keep row
    // locks and multi-statement changes on one checkout until completion.
    fn standalone<T>(
        &self,
        operation: impl FnOnce() -> Result<T, StorageError>,
    ) -> Result<T, StorageError> {
        let guard = TransactionGuard::begin(self)?;
        let value = operation()?;
        guard.commit()?;
        Ok(value)
    }

    fn init_schema(&self) -> Result<(), StorageError> {
        let conn = self.pool.checkout()?;
        let mut client = conn.borrow_mut();
        client
            .batch_execute(
                "
            CREATE TABLE IF NOT EXISTS dblentry_receipts (
                request_key TEXT PRIMARY KEY,
                fingerprint TEXT NOT NULL,
                response TEXT,
                expires_at BIGINT NOT NULL
            );
            CREATE INDEX IF NOT EXISTS dblentry_receipts_expiry ON dblentry_receipts(expires_at);

            CREATE TABLE IF NOT EXISTS entities (
                id TEXT PRIMARY KEY
            );

            INSERT INTO entities (id) VALUES ('default')
                ON CONFLICT (id) DO NOTHING;

            CREATE TABLE IF NOT EXISTS accounts (
                id TEXT NOT NULL,
                account_type TEXT NOT NULL,
                unit_rate_id TEXT,
                entity_id TEXT NOT NULL DEFAULT 'default',
                PRIMARY KEY (entity_id, id)
            );

            CREATE TABLE IF NOT EXISTS rates (
                id TEXT NOT NULL,
                date TEXT NOT NULL,
                value TEXT NOT NULL,
                entity_id TEXT NOT NULL DEFAULT 'default',
                PRIMARY KEY (entity_id, id, date)
            );

            CREATE TABLE IF NOT EXISTS journals (
                id TEXT NOT NULL,
                sequence BIGINT NOT NULL,
                date TEXT NOT NULL,
                description TEXT NOT NULL,
                amount TEXT NOT NULL,
                created_at TEXT NOT NULL,
                entity_id TEXT NOT NULL DEFAULT 'default',
                PRIMARY KEY (entity_id, id),
                UNIQUE (id)
            );

            CREATE TABLE IF NOT EXISTS journal_dimensions (
                journal_id TEXT NOT NULL REFERENCES journals(id),
                dimension_key TEXT NOT NULL,
                dimension_value TEXT NOT NULL
            );

            CREATE TABLE IF NOT EXISTS ledger_entries (
                id BIGSERIAL PRIMARY KEY,
                journal_id TEXT NOT NULL REFERENCES journals(id),
                account_id TEXT NOT NULL,
                date TEXT NOT NULL,
                amount TEXT NOT NULL,
                entity_id TEXT NOT NULL DEFAULT 'default'
            );

            CREATE TABLE IF NOT EXISTS ledger_entry_dimensions (
                ledger_entry_id BIGINT NOT NULL REFERENCES ledger_entries(id),
                dimension_key TEXT NOT NULL,
                dimension_value TEXT NOT NULL
            );

            CREATE INDEX IF NOT EXISTS idx_pg_ledger_account_date
                ON ledger_entries(entity_id, account_id, date);

            CREATE INDEX IF NOT EXISTS idx_pg_ledger_dim
                ON ledger_entry_dimensions(ledger_entry_id);

            CREATE INDEX IF NOT EXISTS idx_pg_rates_lookup
                ON rates(entity_id, id, date);

            CREATE TABLE IF NOT EXISTS sequence_counter (
                id INTEGER PRIMARY KEY CHECK (id = 1),
                value BIGINT NOT NULL
            );

            INSERT INTO sequence_counter (id, value) VALUES (1, 0)
                ON CONFLICT (id) DO NOTHING;

            -- Enable ltree extension (for hierarchical dimensions)
            CREATE EXTENSION IF NOT EXISTS ltree;

            CREATE TABLE IF NOT EXISTS lots (
                id BIGSERIAL PRIMARY KEY,
                account_id TEXT NOT NULL,
                date TEXT NOT NULL,
                units_remaining TEXT NOT NULL,
                cost_per_unit TEXT NOT NULL,
                journal_id TEXT NOT NULL,
                entity_id TEXT NOT NULL DEFAULT 'default'
            );

            CREATE TABLE IF NOT EXISTS lot_dimensions (
                lot_id BIGINT NOT NULL REFERENCES lots(id),
                dimension_key TEXT NOT NULL,
                dimension_value TEXT NOT NULL
            );

            CREATE INDEX IF NOT EXISTS idx_pg_lot_account ON lots(entity_id, account_id);
            CREATE INDEX IF NOT EXISTS idx_pg_lot_dims ON lot_dimensions(lot_id, dimension_key, dimension_value);
            ",
            )
            .map_err(|e| StorageError::DatabaseError(e.to_string()))?;
        Ok(())
    }

    fn next_sequence(client: &mut Client) -> Result<u64, StorageError> {
        let row = client
            .query_one(
                "UPDATE sequence_counter SET value = value + 1 WHERE id = 1 RETURNING value",
                &[],
            )
            .map_err(|e| StorageError::DatabaseError(e.to_string()))?;
        let seq: i64 = row.get(0);
        Ok(seq as u64)
    }
}

fn cost_overflow() -> StorageError {
    StorageError::Other("cost exceeds decimal precision".into())
}

fn date_to_str(d: Date) -> String {
    format!("{:04}-{:02}-{:02}", d.year(), d.month() as u8, d.day())
}

fn str_to_date(s: &str) -> Date {
    let parts: Vec<&str> = s.split('-').collect();
    let year = parts[0].parse::<i32>().unwrap();
    let month = parts[1].parse::<u8>().unwrap();
    let day = parts[2].parse::<u8>().unwrap();
    Date::from_calendar_date(year, Month::try_from(month).unwrap(), day).unwrap()
}

fn account_type_to_str(at: &AccountType) -> &'static str {
    match at {
        AccountType::Asset => "ASSET",
        AccountType::Liability => "LIABILITY",
        AccountType::Equity => "EQUITY",
        AccountType::Income => "INCOME",
        AccountType::Expense => "EXPENSE",
    }
}

fn str_to_account_type(s: &str) -> AccountType {
    match s {
        "ASSET" => AccountType::Asset,
        "LIABILITY" => AccountType::Liability,
        "EQUITY" => AccountType::Equity,
        "INCOME" => AccountType::Income,
        "EXPENSE" => AccountType::Expense,
        _ => AccountType::Asset,
    }
}

fn escape_like(s: &str) -> String {
    let mut result = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '%' | '_' | '\\' => {
                result.push('\\');
                result.push(c);
            }
            _ => result.push(c),
        }
    }
    result
}

fn data_value_to_str(dv: &DataValue) -> String {
    match dv {
        DataValue::Null => "null".to_string(),
        DataValue::Bool(b) => b.to_string(),
        DataValue::Int(i) => i.to_string(),
        DataValue::Money(m) => m.to_string(),
        DataValue::Percentage(p) => p.to_string(),
        DataValue::String(s) => s.to_string(),
        DataValue::Date(d) => date_to_str(*d),
        DataValue::List(items) => format!("{:?}", items),
        DataValue::Map(map) => format!("{:?}", map),
        DataValue::AccountId(id) => id.to_string(),
        DataValue::Dimension((name, value)) => format!("{}={}", name, data_value_to_str(value)),
        DataValue::Statement(stmt) => format!("{:?}", stmt),
        DataValue::TrialBalance(items) => format!("{:?}", items),
        DataValue::Lots(lots) => format!("{:?}", lots),
    }
}

impl StorageBackend for PostgresStorage {
    fn script_lock(&self) -> Option<&dblentry_core::transactions::SessionLock> {
        None
    }

    fn prepare_script(&self, write_entities: &[&str]) -> Result<(), StorageError> {
        let conn = self.pool.checkout()?;
        let mut client = conn.borrow_mut();
        if write_entities.is_empty() {
            // A multi-query report must see a single snapshot while writers run.
            client
                .batch_execute("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ")
                .map_err(|e| StorageError::DatabaseError(e.to_string()))?;
        } else {
            // Coordinate read-modify-write scripts per book, in a stable lock order.
            client
                .query(
                    "SELECT id FROM entities WHERE id = ANY($1) ORDER BY id FOR NO KEY UPDATE",
                    &[&write_entities],
                )
                .map_err(|e| StorageError::DatabaseError(e.to_string()))?;
        }
        Ok(())
    }

    fn request_log(&self) -> Option<&dyn dblentry_core::receipts::RequestLog> {
        Some(self)
    }

    fn create_entity(&self, entity_id: &str) -> Result<(), StorageError> {
        let conn = self.pool.checkout()?;
        let mut client = conn.borrow_mut();
        client
            .execute(
                "INSERT INTO entities (id) VALUES ($1) ON CONFLICT (id) DO NOTHING",
                &[&entity_id],
            )
            .map_err(|e| StorageError::DatabaseError(e.to_string()))?;
        Ok(())
    }

    fn list_entities(&self) -> Vec<Arc<str>> {
        self.try_list_entities().unwrap_or_default()
    }

    fn try_list_entities(&self) -> Result<Vec<Arc<str>>, StorageError> {
        let conn = self.pool.checkout()?;
        let mut client = conn.borrow_mut();
        let rows = client
            .query("SELECT id FROM entities ORDER BY id", &[])
            .map_err(|e| StorageError::DatabaseError(e.to_string()))?;
        Ok(rows
            .iter()
            .map(|row| {
                let id: String = row.get(0);
                Arc::from(id.as_str())
            })
            .collect())
    }

    fn entity_exists(&self, entity_id: &str) -> bool {
        self.try_entity_exists(entity_id).unwrap_or_default()
    }

    fn try_entity_exists(&self, entity_id: &str) -> Result<bool, StorageError> {
        let conn = self.pool.checkout()?;
        let mut client = conn.borrow_mut();
        let result = client.query_one(
            "SELECT COUNT(*) > 0 FROM entities WHERE id = $1",
            &[&entity_id],
        );
        Ok(result
            .map_err(|e| StorageError::DatabaseError(e.to_string()))?
            .get(0))
    }

    fn create_account(
        &self,
        entity_id: &str,
        account: &AccountExpression,
    ) -> Result<(), StorageError> {
        let conn = self.pool.checkout()?;
        let mut client = conn.borrow_mut();
        let unit_rate_id_opt = account.unit_rate_id.as_ref().map(|r| r.as_ref());
        let rows = client
            .execute(
                "INSERT INTO accounts (id, account_type, unit_rate_id, entity_id) VALUES ($1, $2, $3, $4)
                 ON CONFLICT (entity_id, id) DO NOTHING",
                &[&account.id.as_ref(), &account_type_to_str(&account.account_type), &unit_rate_id_opt, &entity_id],
            )
            .map_err(|e| StorageError::DatabaseError(e.to_string()))?;
        if rows == 0 {
            return Err(StorageError::DuplicateAccount(account.id.to_string()));
        }
        Ok(())
    }

    fn create_rate(&self, _entity_id: &str, _rate: &CreateRateCommand) -> Result<(), StorageError> {
        // Rate creation is a no-op; rates are stored via set_rate
        Ok(())
    }

    fn set_rate(&self, entity_id: &str, command: &SetRateCommand) -> Result<(), StorageError> {
        let conn = self.pool.checkout()?;
        let mut client = conn.borrow_mut();
        let date_str = date_to_str(command.date);
        let val_str = command.rate.to_string();
        client
            .execute(
                "INSERT INTO rates (id, date, value, entity_id) VALUES ($1, $2, $3, $4)
                 ON CONFLICT (entity_id, id, date) DO UPDATE SET value = $3",
                &[&command.id.as_ref(), &date_str, &val_str, &entity_id],
            )
            .map_err(|e| StorageError::DatabaseError(e.to_string()))?;
        Ok(())
    }

    fn get_rate(&self, entity_id: &str, id: &str, date: Date) -> Result<Decimal, StorageError> {
        let conn = self.pool.checkout()?;
        let mut client = conn.borrow_mut();
        let date_str = date_to_str(date);
        let result = client.query_opt(
            "SELECT value FROM rates WHERE entity_id = $1 AND id = $2 AND date <= $3 ORDER BY date DESC LIMIT 1",
            &[&entity_id, &id, &date_str],
        );
        match result {
            Ok(Some(row)) => {
                let val: String = row.get(0);
                Decimal::from_str(&val)
                    .map_err(|e| StorageError::DatabaseError(format!("Invalid decimal: {}", e)))
            }
            Ok(None) => Err(StorageError::NoRateFound),
            Err(e) => Err(StorageError::DatabaseError(e.to_string())),
        }
    }

    fn create_journal(
        &self,
        entity_id: &str,
        command: &CreateJournalCommand,
    ) -> Result<(), StorageError> {
        command.validate_balance()?;
        // Also protect callers who continue a manual transaction after
        // a domain error (for example, a missing account on a later leg).
        let guard = TransactionGuard::begin(self)?;
        let conn = self.pool.checkout()?;
        let mut client = conn.borrow_mut();
        let jid = Uuid::new_v4().to_string();
        let seq = Self::next_sequence(&mut client)?;
        let seq_i64 = seq as i64;
        let date_str = date_to_str(command.date);
        let now = OffsetDateTime::now_utc().to_string();
        let amount_str = command.amount.to_string();

        client
            .execute(
                "INSERT INTO journals (id, sequence, date, description, amount, created_at, entity_id)
                 VALUES ($1, $2, $3, $4, $5, $6, $7)",
                &[
                    &jid,
                    &seq_i64,
                    &date_str,
                    &command.description.as_ref(),
                    &amount_str,
                    &now,
                    &entity_id,
                ],
            )
            .map_err(|e| StorageError::DatabaseError(e.to_string()))?;

        for (k, v) in &command.dimensions {
            let dim_val = data_value_to_str(v);
            client
                .execute(
                    "INSERT INTO journal_dimensions (journal_id, dimension_key, dimension_value)
                     VALUES ($1, $2, $3)",
                    &[&jid, &k.as_ref(), &dim_val],
                )
                .map_err(|e| StorageError::DatabaseError(e.to_string()))?;
        }

        for entry in &command.ledger_entries {
            let (account_id, raw_amount) = match entry {
                LedgerEntryCommand::Debit {
                    account_id, amount, ..
                } => (account_id, *amount),
                LedgerEntryCommand::Credit {
                    account_id, amount, ..
                } => (account_id, -*amount),
            };

            let row = client
                .query_opt(
                    "SELECT account_type FROM accounts WHERE entity_id = $1 AND id = $2",
                    &[&entity_id, &account_id.as_ref()],
                )
                .map_err(|e| StorageError::DatabaseError(e.to_string()))?
                .ok_or_else(|| StorageError::AccountNotFound(account_id.to_string()))?;

            let acct_type_str: String = row.get(0);
            let acct_type = str_to_account_type(&acct_type_str);
            let signed_amount = match acct_type {
                AccountType::Asset | AccountType::Expense => raw_amount,
                AccountType::Liability | AccountType::Equity | AccountType::Income => -raw_amount,
            };

            let amount_str = signed_amount.to_string();
            let le_row = client
                .query_one(
                    "INSERT INTO ledger_entries (journal_id, account_id, date, amount, entity_id)
                     VALUES ($1, $2, $3, $4, $5) RETURNING id",
                    &[
                        &jid,
                        &account_id.as_ref(),
                        &date_str,
                        &amount_str,
                        &entity_id,
                    ],
                )
                .map_err(|e| StorageError::DatabaseError(e.to_string()))?;

            let le_id: i64 = le_row.get(0);

            for (k, v) in &command.dimensions {
                let dim_val = data_value_to_str(v);
                client
                    .execute(
                        "INSERT INTO ledger_entry_dimensions (ledger_entry_id, dimension_key, dimension_value)
                         VALUES ($1, $2, $3)",
                        &[&le_id, &k.as_ref(), &dim_val],
                    )
                    .map_err(|e| StorageError::DatabaseError(e.to_string()))?;
            }

            // Handle lot creation for debits with units
            if let LedgerEntryCommand::Debit {
                account_id,
                amount,
                units: Some(unit_count),
            } = entry
            {
                let unit_rate_row = client
                    .query_opt(
                        "SELECT unit_rate_id FROM accounts WHERE entity_id = $1 AND id = $2",
                        &[&entity_id, &account_id.as_ref()],
                    )
                    .map_err(|e| StorageError::DatabaseError(e.to_string()))?;

                let unit_rate_id: Option<String> = unit_rate_row.and_then(|row| row.get(0));

                if unit_rate_id.is_some() {
                    let cost_per_unit = if !unit_count.is_zero() {
                        *amount / *unit_count
                    } else {
                        Decimal::ZERO
                    };
                    let units_str = unit_count.to_string();
                    let cpu_str = cost_per_unit.to_string();
                    let lot_row = client
                        .query_one(
                            "INSERT INTO lots (account_id, date, units_remaining, cost_per_unit, journal_id, entity_id)
                             VALUES ($1, $2, $3, $4, $5, $6) RETURNING id",
                            &[&account_id.as_ref(), &date_str, &units_str, &cpu_str, &jid, &entity_id],
                        )
                        .map_err(|e| StorageError::DatabaseError(e.to_string()))?;

                    let lot_id: i64 = lot_row.get(0);
                    for (k, v) in &command.dimensions {
                        let dim_val = data_value_to_str(v);
                        client
                            .execute(
                                "INSERT INTO lot_dimensions (lot_id, dimension_key, dimension_value)
                                 VALUES ($1, $2, $3)",
                                &[&lot_id, &k.as_ref(), &dim_val],
                            )
                            .map_err(|e| StorageError::DatabaseError(e.to_string()))?;
                    }
                }
            }

            // Handle lot depletion for credits with units (FIFO)
            if let LedgerEntryCommand::Credit {
                account_id,
                units: Some(unit_count),
                ..
            } = entry
            {
                let unit_rate_row = client
                    .query_opt(
                        "SELECT unit_rate_id FROM accounts WHERE entity_id = $1 AND id = $2",
                        &[&entity_id, &account_id.as_ref()],
                    )
                    .map_err(|e| StorageError::DatabaseError(e.to_string()))?;

                let unit_rate_id: Option<String> = unit_rate_row.and_then(|row| row.get(0));

                if unit_rate_id.is_some() {
                    let mut remaining = *unit_count;
                    let lot_rows = client
                        .query(
                            "SELECT id, units_remaining FROM lots
                             WHERE entity_id = $1 AND account_id = $2 AND units_remaining::NUMERIC > 0
                             ORDER BY date ASC, id ASC FOR UPDATE",
                            &[&entity_id, &account_id.as_ref()],
                        )
                        .map_err(|e| StorageError::DatabaseError(e.to_string()))?;

                    for lot_row in &lot_rows {
                        if remaining.is_zero() {
                            break;
                        }
                        let lot_id: i64 = lot_row.get(0);
                        let units_str: String = lot_row.get(1);
                        let lot_units = Decimal::from_str(&units_str).map_err(|e| {
                            StorageError::DatabaseError(format!("Invalid decimal: {}", e))
                        })?;
                        if lot_units <= remaining {
                            remaining -= lot_units;
                            client
                                .execute(
                                    "UPDATE lots SET units_remaining = '0' WHERE id = $1",
                                    &[&lot_id],
                                )
                                .map_err(|e| StorageError::DatabaseError(e.to_string()))?;
                        } else {
                            let new_remaining = (lot_units - remaining).to_string();
                            remaining = Decimal::ZERO;
                            client
                                .execute(
                                    "UPDATE lots SET units_remaining = $1 WHERE id = $2",
                                    &[&new_remaining, &lot_id],
                                )
                                .map_err(|e| StorageError::DatabaseError(e.to_string()))?;
                        }
                    }
                    if remaining > Decimal::ZERO {
                        return Err(StorageError::Other("Insufficient units".into()));
                    }
                }
            }
        }

        drop(client);
        guard.commit()
    }

    fn get_balance(
        &self,
        entity_id: &str,
        account_id: &str,
        date: Date,
        dimension: Option<&(Arc<str>, Arc<DataValue>)>,
    ) -> Result<Decimal, StorageError> {
        let conn = self.pool.checkout()?;
        let mut client = conn.borrow_mut();

        // Verify account exists
        let exists = client
            .query_one(
                "SELECT COUNT(*) > 0 FROM accounts WHERE entity_id = $1 AND id = $2",
                &[&entity_id, &account_id],
            )
            .map_err(|e| StorageError::DatabaseError(e.to_string()))?;
        let acct_exists: bool = exists.get(0);
        if !acct_exists {
            return Err(StorageError::AccountNotFound(account_id.to_string()));
        }

        let date_str = date_to_str(date);

        let total_str: String = match dimension {
            Some((dim_key, dim_val)) => {
                let dim_val_str = data_value_to_str(dim_val);
                let escaped_dim_val_str = escape_like(&dim_val_str);
                let row = client
                    .query_one(
                        "SELECT COALESCE(SUM(le.amount::NUMERIC), 0)::TEXT
                         FROM ledger_entries le
                         JOIN ledger_entry_dimensions led ON led.ledger_entry_id = le.id
                         WHERE le.entity_id = $1 AND le.account_id = $2 AND le.date <= $3
                           AND led.dimension_key = $4
                           AND (led.dimension_value = $5 OR led.dimension_value LIKE $6 || '/%' ESCAPE '\\')",
                        &[&entity_id, &account_id, &date_str, &dim_key.as_ref(), &dim_val_str, &escaped_dim_val_str],
                    )
                    .map_err(|e| StorageError::DatabaseError(e.to_string()))?;
                row.get(0)
            }
            None => {
                let row = client
                    .query_one(
                        "SELECT COALESCE(SUM(le.amount::NUMERIC), 0)::TEXT
                         FROM ledger_entries le
                         WHERE le.entity_id = $1 AND le.account_id = $2 AND le.date <= $3",
                        &[&entity_id, &account_id, &date_str],
                    )
                    .map_err(|e| StorageError::DatabaseError(e.to_string()))?;
                row.get(0)
            }
        };

        decimal_value(&total_str)
    }

    fn get_statement(
        &self,
        entity_id: &str,
        account_id: &str,
        from: Bound<Date>,
        to: Bound<Date>,
        dimension: Option<&(Arc<str>, Arc<DataValue>)>,
    ) -> Result<DataValue, StorageError> {
        let conn = self.pool.checkout()?;
        let mut client = conn.borrow_mut();

        // Verify account exists
        let exists = client
            .query_one(
                "SELECT COUNT(*) > 0 FROM accounts WHERE entity_id = $1 AND id = $2",
                &[&entity_id, &account_id],
            )
            .map_err(|e| StorageError::DatabaseError(e.to_string()))?;
        let acct_exists: bool = exists.get(0);
        if !acct_exists {
            return Err(StorageError::AccountNotFound(account_id.to_string()));
        }

        let balance_date = match from {
            Bound::Included(d) => d.previous_day().unwrap_or(d),
            Bound::Excluded(d) => d,
            Bound::Unbounded => Date::MIN,
        };

        let (from_op, from_str) = match from {
            Bound::Included(d) => (">=", date_to_str(d)),
            Bound::Excluded(d) => (">", date_to_str(d)),
            Bound::Unbounded => (">=", "0000-01-01".to_string()),
        };
        let (to_op, to_str) = match to {
            Bound::Included(d) => ("<=", date_to_str(d)),
            Bound::Excluded(d) => ("<", date_to_str(d)),
            Bound::Unbounded => ("<=", "9999-12-31".to_string()),
        };

        // Opening balance
        let balance_date_str = date_to_str(balance_date);
        let opening_str: String = match dimension {
            Some((dim_key, dim_val)) => {
                let dim_val_str = data_value_to_str(dim_val);
                let escaped_dim_val_str = escape_like(&dim_val_str);
                let row = client
                    .query_one(
                        "SELECT COALESCE(SUM(le.amount::NUMERIC), 0)::TEXT
                         FROM ledger_entries le
                         JOIN ledger_entry_dimensions led ON led.ledger_entry_id = le.id
                         WHERE le.entity_id = $1 AND le.account_id = $2 AND le.date <= $3
                           AND led.dimension_key = $4
                           AND (led.dimension_value = $5 OR led.dimension_value LIKE $6 || '/%' ESCAPE '\\')",
                        &[&entity_id, &account_id, &balance_date_str, &dim_key.as_ref(), &dim_val_str, &escaped_dim_val_str],
                    )
                    .map_err(|e| StorageError::DatabaseError(e.to_string()))?;
                row.get(0)
            }
            None => {
                let row = client
                    .query_one(
                        "SELECT COALESCE(SUM(le.amount::NUMERIC), 0)::TEXT
                         FROM ledger_entries le
                         WHERE le.entity_id = $1 AND le.account_id = $2 AND le.date <= $3",
                        &[&entity_id, &account_id, &balance_date_str],
                    )
                    .map_err(|e| StorageError::DatabaseError(e.to_string()))?;
                row.get(0)
            }
        };
        let mut opening_balance = decimal_value(&opening_str)?;

        // Fetch entries in range
        let query = match dimension {
            Some(_) => format!(
                "SELECT le.journal_id, le.date, j.description, le.amount
                 FROM ledger_entries le
                 JOIN journals j ON j.id = le.journal_id
                 JOIN ledger_entry_dimensions led ON led.ledger_entry_id = le.id
                 WHERE le.entity_id = $1 AND le.account_id = $2 AND le.date {} $3 AND le.date {} $4
                   AND led.dimension_key = $5
                   AND (led.dimension_value = $6 OR led.dimension_value LIKE $7 || '/%' ESCAPE '\\')
                 ORDER BY le.date, le.id",
                from_op, to_op
            ),
            None => format!(
                "SELECT le.journal_id, le.date, j.description, le.amount
                 FROM ledger_entries le
                 JOIN journals j ON j.id = le.journal_id
                 WHERE le.entity_id = $1 AND le.account_id = $2 AND le.date {} $3 AND le.date {} $4
                 ORDER BY le.date, le.id",
                from_op, to_op
            ),
        };

        let rows = match dimension {
            Some((dim_key, dim_val)) => {
                let dim_val_str = data_value_to_str(dim_val);
                let escaped_dim_val_str = escape_like(&dim_val_str);
                client
                    .query(
                        &query,
                        &[
                            &entity_id,
                            &account_id,
                            &from_str,
                            &to_str,
                            &dim_key.as_ref(),
                            &dim_val_str,
                            &escaped_dim_val_str,
                        ],
                    )
                    .map_err(|e| StorageError::DatabaseError(e.to_string()))?
            }
            None => client
                .query(&query, &[&entity_id, &account_id, &from_str, &to_str])
                .map_err(|e| StorageError::DatabaseError(e.to_string()))?,
        };

        let mut result = Vec::new();
        for row in rows {
            let jid_str: String = row.get(0);
            let date_str_row: String = row.get(1);
            let desc: String = row.get(2);
            let amt_str: String = row.get(3);

            let amount = decimal_value(&amt_str)?;
            opening_balance = add_amount(opening_balance, amount)?;
            let journal_id = Uuid::parse_str(&jid_str).map(|u| u.as_u128()).unwrap_or(0);
            result.push(StatementTxn {
                journal_id,
                date: str_to_date(&date_str_row),
                description: Arc::from(desc.as_str()),
                amount,
                balance: opening_balance,
            });
        }

        Ok(DataValue::Statement(result))
    }

    fn get_accrual_movements(
        &self,
        entity_id: &str,
        account_id: &str,
        dimension_key: &str,
        from: Date,
        to: Date,
    ) -> Result<AccrualMovements, StorageError> {
        let conn = self.pool.checkout()?;
        let mut client = conn.borrow_mut();
        let rows = client.query(
            "SELECT led.dimension_value, greatest(le.date, $4::text), SUM(le.amount::numeric)::text
             FROM ledger_entries le
             JOIN ledger_entry_dimensions led ON led.ledger_entry_id = le.id
             WHERE le.entity_id = $1 AND le.account_id = $2 AND led.dimension_key = $3
               AND le.date <= $5
             GROUP BY 1, 2",
            &[&entity_id, &account_id, &dimension_key, &date_to_str(from), &date_to_str(to)]
        ).map_err(|e| StorageError::DatabaseError(e.to_string()))?;
        let mut movements = AccrualMovements::new();
        for row in rows {
            let value: &str = row.get(0);
            let day = str_to_date(row.get(1));
            let amount = decimal_value(row.get(2))?;
            let key = Arc::new(DataValue::String(Arc::from(value)));
            movements.entry(day).or_default().insert(key, amount);
        }
        Ok(movements)
    }

    fn get_dimension_values(
        &self,
        entity_id: &str,
        account_id: &str,
        dimension_key: Arc<str>,
        from: Date,
        to: Date,
    ) -> Result<HashSet<Arc<DataValue>>, StorageError> {
        let conn = self.pool.checkout()?;
        let mut client = conn.borrow_mut();

        // Ledger dates are text. In some collations a negative sentinel year
        // sorts after positive years, so omit the lower bound for all history.
        let lower_bound = (from != Date::MIN).then(|| date_to_str(from));
        let rows = client
            .query(
                "SELECT DISTINCT led.dimension_value
                 FROM ledger_entries le
                 JOIN ledger_entry_dimensions led ON led.ledger_entry_id = le.id
                 WHERE le.entity_id = $1 AND le.account_id = $2 AND led.dimension_key = $3
                   AND ($4::text IS NULL OR le.date >= $4) AND le.date <= $5",
                &[
                    &entity_id,
                    &account_id,
                    &dimension_key.as_ref(),
                    &lower_bound,
                    &date_to_str(to),
                ],
            )
            .map_err(|e| StorageError::DatabaseError(e.to_string()))?;

        let mut result = HashSet::new();
        for row in rows {
            let val: String = row.get(0);
            result.insert(Arc::new(DataValue::String(Arc::from(val.as_str()))));
        }
        Ok(result)
    }

    fn list_accounts(&self, entity_id: &str) -> Vec<(Arc<str>, AccountType)> {
        self.try_list_accounts(entity_id).unwrap_or_default()
    }

    fn try_list_accounts(
        &self,
        entity_id: &str,
    ) -> Result<dblentry_core::storage::AccountList, StorageError> {
        let conn = self.pool.checkout()?;
        let mut client = conn.borrow_mut();
        let rows = client
            .query(
                "SELECT id, account_type FROM accounts WHERE entity_id = $1 ORDER BY id",
                &[&entity_id],
            )
            .map_err(|e| StorageError::DatabaseError(e.to_string()))?;

        Ok(rows
            .iter()
            .map(|row| {
                let id: String = row.get(0);
                let at: String = row.get(1);
                (Arc::from(id.as_str()), str_to_account_type(&at))
            })
            .collect())
    }

    fn list_rates(&self, entity_id: &str) -> Vec<Arc<str>> {
        self.try_list_rates(entity_id).unwrap_or_default()
    }

    fn try_list_rates(&self, entity_id: &str) -> Result<Vec<Arc<str>>, StorageError> {
        let conn = self.pool.checkout()?;
        let mut client = conn.borrow_mut();
        let rows = client
            .query(
                "SELECT DISTINCT id FROM rates WHERE entity_id = $1 ORDER BY id",
                &[&entity_id],
            )
            .map_err(|e| StorageError::DatabaseError(e.to_string()))?;

        Ok(rows
            .iter()
            .map(|row| {
                let id: String = row.get(0);
                Arc::from(id.as_str())
            })
            .collect())
    }

    fn begin_transaction(&self) -> Result<TransactionId, StorageError> {
        self.pool.begin()
    }

    fn commit_transaction(&self, tx_id: TransactionId) -> Result<(), StorageError> {
        self.pool.finish(tx_id, true)
    }

    fn rollback_transaction(&self, tx_id: TransactionId) -> Result<(), StorageError> {
        self.pool.finish(tx_id, false)
    }

    fn get_lots(
        &self,
        entity_id: &str,
        account_id: &str,
        dimension: Option<&(Arc<str>, Arc<DataValue>)>,
    ) -> Result<Vec<LotItem>, StorageError> {
        let conn = self.pool.checkout()?;
        let mut client = conn.borrow_mut();

        let lot_rows: Vec<(i64, String, String, String)> = match dimension {
            Some((dim_key, dim_val)) => {
                let dim_val_str = data_value_to_str(dim_val);
                let escaped_dim_val_str = escape_like(&dim_val_str);
                let rows = client
                    .query(
                        "SELECT l.id, l.date, l.units_remaining, l.cost_per_unit FROM lots l
                         WHERE l.entity_id = $1 AND l.account_id = $2 AND l.units_remaining::NUMERIC > 0
                           AND EXISTS (
                             SELECT 1 FROM lot_dimensions ld
                             WHERE ld.lot_id = l.id AND ld.dimension_key = $3
                               AND (ld.dimension_value = $4 OR ld.dimension_value LIKE $5 || '/%' ESCAPE '\\')
                           )
                         ORDER BY l.date ASC",
                        &[&entity_id, &account_id, &dim_key.as_ref(), &dim_val_str, &escaped_dim_val_str],
                    )
                    .map_err(|e| StorageError::DatabaseError(e.to_string()))?;
                rows.iter()
                    .map(|r| (r.get(0), r.get(1), r.get(2), r.get(3)))
                    .collect()
            }
            None => {
                let rows = client
                    .query(
                        "SELECT l.id, l.date, l.units_remaining, l.cost_per_unit FROM lots l
                         WHERE l.entity_id = $1 AND l.account_id = $2 AND l.units_remaining::NUMERIC > 0
                         ORDER BY l.date ASC",
                        &[&entity_id, &account_id],
                    )
                    .map_err(|e| StorageError::DatabaseError(e.to_string()))?;
                rows.iter()
                    .map(|r| (r.get(0), r.get(1), r.get(2), r.get(3)))
                    .collect()
            }
        };

        let mut result = Vec::new();
        for (lot_id, date_str, units_str, cpu_str) in lot_rows {
            let units = Decimal::from_str(&units_str)
                .map_err(|e| StorageError::DatabaseError(format!("Invalid decimal: {}", e)))?;
            let cost_per_unit = Decimal::from_str(&cpu_str)
                .map_err(|e| StorageError::DatabaseError(format!("Invalid decimal: {}", e)))?;

            // Fetch dimensions for this lot
            let mut dims = BTreeMap::new();
            let dim_rows = client
                .query(
                    "SELECT dimension_key, dimension_value FROM lot_dimensions WHERE lot_id = $1",
                    &[&lot_id],
                )
                .map_err(|e| StorageError::DatabaseError(e.to_string()))?;
            for dim_row in &dim_rows {
                let k: String = dim_row.get(0);
                let v: String = dim_row.get(1);
                dims.insert(
                    Arc::from(k.as_str()),
                    Arc::new(DataValue::String(Arc::from(v.as_str()))),
                );
            }

            result.push(LotItem {
                date: str_to_date(&date_str),
                units,
                cost_per_unit,
                total_cost: units * cost_per_unit,
                dimensions: dims,
            });
        }

        Ok(result)
    }

    fn get_total_units(
        &self,
        entity_id: &str,
        account_id: &str,
        dimension: Option<&(Arc<str>, Arc<DataValue>)>,
    ) -> Result<Decimal, StorageError> {
        let conn = self.pool.checkout()?;
        let mut client = conn.borrow_mut();

        let total_str: String = match dimension {
            Some((dim_key, dim_val)) => {
                let dim_val_str = data_value_to_str(dim_val);
                let escaped_dim_val_str = escape_like(&dim_val_str);
                let row = client
                    .query_one(
                        "SELECT COALESCE(SUM(l.units_remaining::NUMERIC), 0)::TEXT FROM lots l
                         WHERE l.entity_id = $1 AND l.account_id = $2 AND l.units_remaining::NUMERIC > 0
                           AND EXISTS (
                             SELECT 1 FROM lot_dimensions ld
                             WHERE ld.lot_id = l.id AND ld.dimension_key = $3
                               AND (ld.dimension_value = $4 OR ld.dimension_value LIKE $5 || '/%' ESCAPE '\\')
                           )",
                        &[&entity_id, &account_id, &dim_key.as_ref(), &dim_val_str, &escaped_dim_val_str],
                    )
                    .map_err(|e| StorageError::DatabaseError(e.to_string()))?;
                row.get(0)
            }
            None => {
                let row = client
                    .query_one(
                        "SELECT COALESCE(SUM(l.units_remaining::NUMERIC), 0)::TEXT FROM lots l
                         WHERE l.entity_id = $1 AND l.account_id = $2 AND l.units_remaining::NUMERIC > 0",
                        &[&entity_id, &account_id],
                    )
                    .map_err(|e| StorageError::DatabaseError(e.to_string()))?;
                row.get(0)
            }
        };

        decimal_value(&total_str)
    }

    fn deplete_lots(
        &self,
        entity_id: &str,
        account_id: &str,
        units: Decimal,
        method: &CostMethod,
        dimensions: &BTreeMap<Arc<str>, Arc<DataValue>>,
    ) -> Result<Decimal, StorageError> {
        if self.pool.pinned().is_none() {
            return self.standalone(|| {
                self.deplete_lots(entity_id, account_id, units, method, dimensions)
            });
        }
        let conn = self.pool.checkout()?;
        let mut client = conn.borrow_mut();

        // All mutations lock in (date, id) order. Apply LIFO only after
        // locking the complete set, including for dimension-filtered sales.
        let mut lot_rows: Vec<(i64, String, String)> = if dimensions.is_empty() {
            let query = "SELECT id, units_remaining, cost_per_unit FROM lots
                 WHERE entity_id = $1 AND account_id = $2 AND units_remaining::NUMERIC > 0
                 ORDER BY date ASC, id ASC FOR UPDATE";
            let rows = client
                .query(query, &[&entity_id, &account_id])
                .map_err(|e| StorageError::DatabaseError(e.to_string()))?;
            rows.iter()
                .map(|r| (r.get(0), r.get(1), r.get(2)))
                .collect()
        } else {
            // Build dimension filter: all dimension key/value pairs must match (prefix)
            let dim_conditions: Vec<String> = dimensions.iter().enumerate().map(|(i, _)| {
                let p1 = 3 + i * 3;
                let p2 = 4 + i * 3;
                let p3 = 5 + i * 3;
                format!(
                    "EXISTS (SELECT 1 FROM lot_dimensions ld{i} WHERE ld{i}.lot_id = lots.id AND ld{i}.dimension_key = ${p1} AND (ld{i}.dimension_value = ${p2} OR ld{i}.dimension_value LIKE ${p3} || '/%' ESCAPE '\\'))"
                )
            }).collect();

            let query = format!(
                "SELECT id, units_remaining, cost_per_unit FROM lots
                 WHERE entity_id = $1 AND account_id = $2 AND units_remaining::NUMERIC > 0
                   AND {}
                 ORDER BY date ASC, id ASC FOR UPDATE",
                dim_conditions.join(" AND ")
            );

            // Build params: entity_id + account_id + triples of (key, value, escaped_value)
            let mut param_values: Vec<String> = Vec::new();
            param_values.push(entity_id.to_string());
            param_values.push(account_id.to_string());
            for (k, v) in dimensions {
                param_values.push(k.to_string());
                let val = data_value_to_str(v);
                param_values.push(val.clone());
                param_values.push(escape_like(&val));
            }
            let param_refs: Vec<&(dyn postgres::types::ToSql + Sync)> = param_values
                .iter()
                .map(|s| s as &(dyn postgres::types::ToSql + Sync))
                .collect();

            let rows = client
                .query(&query, &param_refs)
                .map_err(|e| StorageError::DatabaseError(e.to_string()))?;
            rows.iter()
                .map(|r| (r.get(0), r.get(1), r.get(2)))
                .collect()
        };

        let mut available = dblentry_core::decimal::ExactSum::default();
        for (_, amount, _) in &lot_rows {
            available.push(decimal_value(amount)?);
        }
        if !available.covers(units) {
            return Err(StorageError::Other("Insufficient units".into()));
        }
        if matches!(method, CostMethod::Average) {
            // Calculate weighted average cost across all matching lots
            let mut total_units = Decimal::ZERO;
            let mut total_cost = Decimal::ZERO;
            for (_, units_str, cpu_str) in &lot_rows {
                let lot_units = Decimal::from_str(units_str)
                    .map_err(|e| StorageError::DatabaseError(format!("Invalid decimal: {}", e)))?;
                let cpu = Decimal::from_str(cpu_str)
                    .map_err(|e| StorageError::DatabaseError(format!("Invalid decimal: {}", e)))?;
                total_units = add_amount(total_units, lot_units)?;
                total_cost = add_amount(
                    total_cost,
                    lot_units.checked_mul(cpu).ok_or_else(cost_overflow)?,
                )?;
            }

            if total_units.is_zero() {
                return Ok(Decimal::ZERO);
            }

            let avg_cost = total_cost
                .checked_div(total_units)
                .ok_or_else(cost_overflow)?;
            let mut remaining = units;
            let mut cost_basis = Decimal::ZERO;

            for (lot_id, units_str, _) in &lot_rows {
                if remaining.is_zero() {
                    break;
                }
                let lot_units = Decimal::from_str(units_str)
                    .map_err(|e| StorageError::DatabaseError(format!("Invalid decimal: {}", e)))?;
                if lot_units <= remaining {
                    remaining -= lot_units;
                    cost_basis = cost_basis
                        .checked_add(lot_units.checked_mul(avg_cost).ok_or_else(cost_overflow)?)
                        .ok_or_else(cost_overflow)?;
                    client
                        .execute(
                            "UPDATE lots SET units_remaining = '0' WHERE id = $1",
                            &[lot_id],
                        )
                        .map_err(|e| StorageError::DatabaseError(e.to_string()))?;
                } else {
                    cost_basis = cost_basis
                        .checked_add(remaining.checked_mul(avg_cost).ok_or_else(cost_overflow)?)
                        .ok_or_else(cost_overflow)?;
                    let new_remaining = (lot_units - remaining).to_string();
                    remaining = Decimal::ZERO;
                    client
                        .execute(
                            "UPDATE lots SET units_remaining = $1 WHERE id = $2",
                            &[&new_remaining, lot_id],
                        )
                        .map_err(|e| StorageError::DatabaseError(e.to_string()))?;
                }
            }

            Ok(cost_basis)
        } else {
            if matches!(method, CostMethod::Lifo) {
                lot_rows.reverse();
            }
            let mut remaining = units;
            let mut cost_basis = Decimal::ZERO;

            for (lot_id, units_str, cpu_str) in &lot_rows {
                if remaining.is_zero() {
                    break;
                }
                let lot_units = Decimal::from_str(units_str)
                    .map_err(|e| StorageError::DatabaseError(format!("Invalid decimal: {}", e)))?;
                let cpu = Decimal::from_str(cpu_str)
                    .map_err(|e| StorageError::DatabaseError(format!("Invalid decimal: {}", e)))?;
                if lot_units <= remaining {
                    remaining -= lot_units;
                    cost_basis = cost_basis
                        .checked_add(lot_units.checked_mul(cpu).ok_or_else(cost_overflow)?)
                        .ok_or_else(cost_overflow)?;
                    client
                        .execute(
                            "UPDATE lots SET units_remaining = '0' WHERE id = $1",
                            &[lot_id],
                        )
                        .map_err(|e| StorageError::DatabaseError(e.to_string()))?;
                } else {
                    cost_basis = cost_basis
                        .checked_add(remaining.checked_mul(cpu).ok_or_else(cost_overflow)?)
                        .ok_or_else(cost_overflow)?;
                    let new_remaining = (lot_units - remaining).to_string();
                    remaining = Decimal::ZERO;
                    client
                        .execute(
                            "UPDATE lots SET units_remaining = $1 WHERE id = $2",
                            &[&new_remaining, lot_id],
                        )
                        .map_err(|e| StorageError::DatabaseError(e.to_string()))?;
                }
            }

            Ok(cost_basis)
        }
    }

    fn split_lots(
        &self,
        entity_id: &str,
        account_id: &str,
        new_per_old: Decimal,
        dimension: Option<&(Arc<str>, Arc<DataValue>)>,
    ) -> Result<(), StorageError> {
        self.split_lots_by_ratio(entity_id, account_id, new_per_old, Decimal::ONE, dimension)
    }

    fn split_lots_by_ratio(
        &self,
        entity_id: &str,
        account_id: &str,
        new_units: Decimal,
        old_units: Decimal,
        dimension: Option<&(Arc<str>, Arc<DataValue>)>,
    ) -> Result<(), StorageError> {
        let ratio = SplitRatio::new(new_units, old_units)?;
        let (key, value) = dimension
            .map(|(key, value)| (Some(key.as_ref()), data_value_to_str(value)))
            .unwrap_or_default();
        self.standalone(|| {
            let conn = self.pool.checkout()?;
            let mut client = conn.borrow_mut();
            let rows = client.query(
                "SELECT id, units_remaining, cost_per_unit FROM lots
                 WHERE entity_id = $1 AND account_id = $2 AND units_remaining::NUMERIC > 0
                   AND ($3::TEXT IS NULL OR EXISTS (
                     SELECT 1 FROM lot_dimensions ld
                     WHERE ld.lot_id = lots.id AND ld.dimension_key = $3
                       AND (ld.dimension_value = $4 OR ld.dimension_value LIKE $5 || '/%' ESCAPE '\\')
                   )) ORDER BY date ASC, id ASC FOR UPDATE",
                &[&entity_id,&account_id,&key,&value,&escape_like(&value)]
            ).map_err(|e| StorageError::DatabaseError(e.to_string()))?;
            let mut ids = Vec::<i64>::new();
            let mut units = Vec::new();
            let mut prices = Vec::new();
            for row in rows {
                ids.push(row.get(0));
                units.push(ratio.units(decimal_value(row.get(1))?)?.to_string());
                prices.push(ratio.price(decimal_value(row.get(2))?)?.to_string());
            }
            client
                .execute(
                    "UPDATE lots SET units_remaining = v.units, cost_per_unit = v.price
                 FROM unnest($1::bigint[], $2::text[], $3::text[]) AS v(id, units, price)
                 WHERE lots.id = v.id",
                    &[&ids, &units, &prices],
                )
                .map_err(|e| StorageError::DatabaseError(e.to_string()))?;
            Ok(())
        })
    }

    fn get_unit_rate_id(&self, entity_id: &str, account_id: &str) -> Option<Arc<str>> {
        self.try_get_unit_rate_id(entity_id, account_id)
            .unwrap_or_default()
    }

    fn try_get_unit_rate_id(
        &self,
        entity_id: &str,
        account_id: &str,
    ) -> Result<Option<Arc<str>>, StorageError> {
        let conn = self.pool.checkout()?;
        let mut client = conn.borrow_mut();
        let result = client.query_opt(
            "SELECT unit_rate_id FROM accounts WHERE entity_id = $1 AND id = $2",
            &[&entity_id, &account_id],
        );
        Ok(result
            .map_err(|e| StorageError::DatabaseError(e.to_string()))?
            .and_then(|row| row.get::<_, Option<String>>(0))
            .map(Arc::from))
    }

    fn is_unit_account(&self, entity_id: &str, account_id: &str) -> bool {
        self.get_unit_rate_id(entity_id, account_id).is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore]
    fn panicking_standalone_operation_releases_the_worker_session() {
        let url = std::env::var("DBLENTRY_TEST_POSTGRES_URL").unwrap();
        let storage = PostgresStorage::with_pool_size(&url, 1).unwrap();
        let abandoned = Uuid::new_v4().to_string();
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _: Result<(), _> = storage.standalone(|| {
                storage.create_entity(&abandoned)?;
                panic!("aborted operation");
            });
        }));
        assert!(result.is_err());
        assert!(storage.pool.pinned().is_none());
        assert!(!storage.entity_exists(&abandoned));
        let next = Uuid::new_v4().to_string();
        storage.standalone(|| storage.create_entity(&next)).unwrap();
        let observer = PostgresStorage::with_pool_size(&url, 1).unwrap();
        assert!(observer.entity_exists(&next));
    }
}
