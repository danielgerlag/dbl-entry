use dblentry_core::depletion::Holding;
use dblentry_core::dimensions::{decode, encode};
use dblentry_core::models::write::LotAction;
mod inventory;
mod receipts;
use dblentry_core::decimal::SplitRatio;
use dblentry_core::transactions::{SessionLock, SqlTransactions};
use std::{
    collections::{BTreeMap, HashSet},
    ops::Bound,
    str::FromStr,
    sync::{Arc, Mutex},
};

use dblentry_core::decimal::{add_amount, decimal_value, ExactSum};
use rusqlite::functions::{Aggregate, Context, FunctionFlags};
use rusqlite::{params, Connection};
use rust_decimal::Decimal;
use time::{Date, Month, OffsetDateTime};
use uuid::Uuid;

use dblentry_core::storage::AccrualMovements;
use dblentry_core::{
    AccountExpression, AccountType, CostMethod, CreateRateCommand, DataValue, LotItem,
    SetRateCommand, StatementTxn, StorageBackend, StorageError, TransactionId,
};

// SQLite's SUM coerces decimal text to binary floating point. Keep the
// accumulator and the value returned to the caller in decimal form.
struct DecimalSum;

fn user_error(error: StorageError) -> rusqlite::Error {
    rusqlite::Error::UserFunctionError(Box::new(error))
}

fn read_decimal(ctx: &Context<'_>, idx: usize) -> rusqlite::Result<Decimal> {
    decimal_value(&ctx.get::<String>(idx)?).map_err(user_error)
}

impl Aggregate<ExactSum, String> for DecimalSum {
    fn init(&self, _: &mut Context<'_>) -> rusqlite::Result<ExactSum> {
        Ok(ExactSum::default())
    }

    fn step(&self, ctx: &mut Context<'_>, sum: &mut ExactSum) -> rusqlite::Result<()> {
        let amount = read_decimal(ctx, 0)?;
        sum.push(amount);
        Ok(())
    }

    fn finalize(&self, _: &mut Context<'_>, sum: Option<ExactSum>) -> rusqlite::Result<String> {
        // Intermediate totals can exceed Decimal::MAX before later entries cancel.
        Ok(sum.unwrap_or_default().into_exact_string())
    }
}

pub struct SqliteStorage {
    session: SessionLock,
    conn: Mutex<Connection>,
    transactions: Mutex<SqlTransactions>,
}

impl SqliteStorage {
    pub fn new(path: &str) -> Result<Self, StorageError> {
        let conn = if path == ":memory:" {
            Connection::open_in_memory()
        } else {
            Connection::open(path)
        }
        .map_err(|e| StorageError::DatabaseError(e.to_string()))?;

        conn.create_aggregate_function("decimal_sum", 1, FunctionFlags::SQLITE_UTF8, DecimalSum)
            .map_err(|e| StorageError::DatabaseError(e.to_string()))?;

        let flags = FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC;
        conn.create_scalar_function("decimal_positive", 1, flags, |ctx| {
            Ok(read_decimal(ctx, 0)? > Decimal::ZERO)
        })
        .map_err(|e| StorageError::DatabaseError(e.to_string()))?;
        conn.execute_batch("PRAGMA journal_mode=WAL; PRAGMA foreign_keys=ON;")
            .map_err(|e| StorageError::DatabaseError(e.to_string()))?;

        let storage = Self {
            session: SessionLock::default(),
            conn: Mutex::new(conn),
            transactions: Mutex::default(),
        };
        storage.init_schema()?;
        Ok(storage)
    }

    // SQLite can roll back the entire transaction on a statement error.
    // Never open a top-level SAVEPOINT under a stale outer transaction ID.
    fn transaction_stack(&self) -> std::sync::MutexGuard<'_, SqlTransactions> {
        let mut stack = self.transactions.lock().unwrap();
        if stack.is_active() && self.conn.lock().unwrap().is_autocommit() {
            *stack = SqlTransactions::default();
        }
        stack
    }

    fn execute_boundary(&self, sql: &str) -> Result<(), StorageError> {
        tracing::debug!(sql, "Executing transaction boundary");
        self.conn
            .lock()
            .unwrap()
            .execute_batch(sql)
            .map_err(|e| StorageError::DatabaseError(e.to_string()))
    }

    fn init_schema(&self) -> Result<(), StorageError> {
        let mut conn = self.conn.lock().unwrap();
        conn.execute_batch(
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

            INSERT OR IGNORE INTO entities (id) VALUES ('default');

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
                id TEXT PRIMARY KEY,
                sequence INTEGER NOT NULL,
                date TEXT NOT NULL,
                description TEXT NOT NULL,
                amount TEXT NOT NULL,
                created_at TEXT NOT NULL,
                entity_id TEXT NOT NULL DEFAULT 'default'
            );

            CREATE TABLE IF NOT EXISTS journal_dimensions (
                journal_id TEXT NOT NULL,
                dimension_key TEXT NOT NULL,
                dimension_value TEXT NOT NULL,
                FOREIGN KEY (journal_id) REFERENCES journals(id)
            );

            CREATE TABLE IF NOT EXISTS ledger_entries (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                journal_id TEXT NOT NULL,
                account_id TEXT NOT NULL,
                date TEXT NOT NULL,
                amount TEXT NOT NULL,
                entity_id TEXT NOT NULL DEFAULT 'default',
                FOREIGN KEY (journal_id) REFERENCES journals(id),
                FOREIGN KEY (entity_id, account_id) REFERENCES accounts(entity_id, id)
            );

            CREATE TABLE IF NOT EXISTS ledger_entry_dimensions (
                ledger_entry_id INTEGER NOT NULL,
                dimension_key TEXT NOT NULL,
                dimension_value TEXT NOT NULL,
                FOREIGN KEY (ledger_entry_id) REFERENCES ledger_entries(id)
            );

            CREATE INDEX IF NOT EXISTS idx_ledger_account_date
                ON ledger_entries(entity_id, account_id, date);

            CREATE INDEX IF NOT EXISTS idx_ledger_dim
                ON ledger_entry_dimensions(ledger_entry_id);

            CREATE INDEX IF NOT EXISTS idx_rates_lookup
                ON rates(entity_id, id, date);

            CREATE TABLE IF NOT EXISTS sequence_counter (
                id INTEGER PRIMARY KEY CHECK (id = 1),
                value INTEGER NOT NULL
            );

            INSERT OR IGNORE INTO sequence_counter (id, value) VALUES (1, 0);

            CREATE TABLE IF NOT EXISTS lots (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                account_id TEXT NOT NULL,
                date TEXT NOT NULL,
                units_remaining TEXT NOT NULL,
                cost_per_unit TEXT NOT NULL,
                journal_id TEXT NOT NULL,
                entity_id TEXT NOT NULL DEFAULT 'default',
                FOREIGN KEY (entity_id, account_id) REFERENCES accounts(entity_id, id)
            );

            CREATE TABLE IF NOT EXISTS lot_history (
                lot_id INTEGER NOT NULL REFERENCES lots(id) ON DELETE CASCADE,
                changed_on TEXT NOT NULL,
                units_remaining TEXT NOT NULL,
                cost_per_unit TEXT NOT NULL,
                remaining_cost TEXT,
                PRIMARY KEY (lot_id, changed_on)
            );

            CREATE TABLE IF NOT EXISTS lot_dimensions (
                lot_id INTEGER NOT NULL,
                dimension_key TEXT NOT NULL,
                dimension_value TEXT NOT NULL,
                FOREIGN KEY (lot_id) REFERENCES lots(id)
            );

            CREATE INDEX IF NOT EXISTS idx_lot_account ON lots(entity_id, account_id);
            CREATE INDEX IF NOT EXISTS idx_lot_dims ON lot_dimensions(lot_id, dimension_key, dimension_value);
            ",
        )
        .map_err(|e| StorageError::DatabaseError(e.to_string()))?;

        // Serialize upgrades across processes opening the same database.
        let tx = conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(|e| StorageError::DatabaseError(e.to_string()))?;
        let exists: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM pragma_table_info('lots') WHERE name='remaining_cost')", [], |r| r.get(0))
            .map_err(|e| StorageError::DatabaseError(e.to_string()))?;
        if !exists {
            tx.execute_batch("ALTER TABLE lots ADD COLUMN remaining_cost TEXT")
                .map_err(|e| StorageError::DatabaseError(e.to_string()))?;
        }
        let has_definitions: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='rate_definitions')",
            [], |row| row.get(0))
            .map_err(|e| StorageError::DatabaseError(e.to_string()))?;
        if !has_definitions {
            tx.execute_batch(
                "CREATE TABLE rate_definitions (
                    entity_id TEXT NOT NULL,
                    id TEXT NOT NULL,
                    PRIMARY KEY(entity_id, id)
                );
                INSERT INTO rate_definitions (entity_id, id)
                    SELECT DISTINCT entity_id, id FROM rates;",
            )
            .map_err(|e| StorageError::DatabaseError(e.to_string()))?;
        }
        // Recover the latest change once on upgrade. Subsequent purchases
        // read the date with the existing account primary-key lookup.
        let has_change_date: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM pragma_table_info('accounts') WHERE name='last_lot_change')", [], |r| r.get(0))
            .map_err(|e| StorageError::DatabaseError(e.to_string()))?;
        if !has_change_date {
            tx.execute_batch(
                "ALTER TABLE accounts ADD COLUMN last_lot_change TEXT;
                UPDATE accounts SET last_lot_change=history.latest
                FROM (SELECT l.entity_id, l.account_id, MAX(h.changed_on) AS latest
                      FROM lot_history h JOIN lots l ON l.id=h.lot_id
                      GROUP BY l.entity_id, l.account_id) AS history
                WHERE accounts.entity_id=history.entity_id AND accounts.id=history.account_id;",
            )
            .map_err(|e| StorageError::DatabaseError(e.to_string()))?;
        }
        // No type information survives in legacy rows. Keep their literal
        // values (even numeric-looking strings) and default their type to text.
        for table in [
            "journal_dimensions",
            "ledger_entry_dimensions",
            "lot_dimensions",
        ] {
            let exists: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM pragma_table_info(?1) WHERE name='dimension_type')",
                [table], |row| row.get(0))
                .map_err(|e| StorageError::DatabaseError(e.to_string()))?;
            if !exists {
                tx.execute_batch(&format!(
                    "ALTER TABLE {table} ADD COLUMN dimension_type TEXT NOT NULL DEFAULT 'string'"
                ))
                .map_err(|e| StorageError::DatabaseError(e.to_string()))?;
            }
        }
        tx.commit()
            .map_err(|e| StorageError::DatabaseError(e.to_string()))?;
        Ok(())
    }

    fn next_sequence(conn: &Connection) -> Result<u64, StorageError> {
        conn.execute(
            "UPDATE sequence_counter SET value = value + 1 WHERE id = 1",
            [],
        )
        .map_err(|e| StorageError::DatabaseError(e.to_string()))?;
        let seq: u64 = conn
            .query_row("SELECT value FROM sequence_counter WHERE id = 1", [], |r| {
                r.get(0)
            })
            .map_err(|e| StorageError::DatabaseError(e.to_string()))?;
        Ok(seq)
    }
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

impl StorageBackend for SqliteStorage {
    fn session_lock(&self) -> &SessionLock {
        &self.session
    }

    fn request_log(&self) -> Option<&dyn dblentry_core::receipts::RequestLog> {
        Some(self)
    }

    fn create_entity(&self, entity_id: &str) -> Result<(), StorageError> {
        let _session = self.session.lock();
        let conn = self.conn.lock().unwrap();
        // Reserve names with orphaned books or rates left by older writers.
        let inserted = conn
            .execute(
                "INSERT INTO entities (id) SELECT ?1
                 WHERE NOT EXISTS (SELECT 1 FROM accounts WHERE entity_id = ?1)
                   AND NOT EXISTS (SELECT 1 FROM rate_definitions WHERE entity_id = ?1)
                   AND NOT EXISTS (SELECT 1 FROM rates WHERE entity_id = ?1)
                 ON CONFLICT (id) DO NOTHING",
                params![entity_id],
            )
            .map_err(|e| StorageError::DatabaseError(e.to_string()))?;
        if inserted == 0 {
            return Err(StorageError::EntityAlreadyExists(entity_id.into()));
        }
        Ok(())
    }

    fn list_entities(&self) -> Vec<Arc<str>> {
        self.try_list_entities().unwrap_or_default()
    }

    fn try_list_entities(&self) -> Result<Vec<Arc<str>>, StorageError> {
        let _session = self.session.lock();
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn
            .prepare("SELECT id FROM entities ORDER BY id")
            .map_err(|e| StorageError::DatabaseError(e.to_string()))?;
        let rows = stmt
            .query_map([], |row| {
                let id: String = row.get(0)?;
                Ok(id)
            })
            .map_err(|e| StorageError::DatabaseError(e.to_string()))?;
        rows.map(|id| {
            id.map(Arc::from)
                .map_err(|e| StorageError::DatabaseError(e.to_string()))
        })
        .collect()
    }

    fn entity_exists(&self, entity_id: &str) -> bool {
        self.try_entity_exists(entity_id).unwrap_or_default()
    }

    fn try_entity_exists(&self, entity_id: &str) -> Result<bool, StorageError> {
        let _session = self.session.lock();
        let conn = self.conn.lock().unwrap();
        let count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM entities WHERE id = ?1",
                params![entity_id],
                |row| row.get(0),
            )
            .map_err(|e| StorageError::DatabaseError(e.to_string()))?;
        Ok(count > 0)
    }

    fn create_account(
        &self,
        entity_id: &str,
        account: &AccountExpression,
    ) -> Result<(), StorageError> {
        let _session = self.session.lock();
        self.require_entity(entity_id)?;
        let conn = self.conn.lock().unwrap();
        let unit_rate_id = account.unit_rate_id.as_ref().map(|s| s.to_string());
        let rows = conn.execute(
            "INSERT INTO accounts (id, account_type, unit_rate_id, entity_id) VALUES (?1, ?2, ?3, ?4) ON CONFLICT DO NOTHING",
            params![account.id.as_ref(), account_type_to_str(&account.account_type), unit_rate_id, entity_id],
        )
        .map_err(|e| StorageError::DatabaseError(e.to_string()))?;
        if rows == 0 {
            return Err(StorageError::DuplicateAccount(account.id.to_string()));
        }
        Ok(())
    }

    fn create_rate(&self, entity_id: &str, rate: &CreateRateCommand) -> Result<(), StorageError> {
        let _session = self.session.lock();
        self.require_entity(entity_id)?;
        self.conn
            .lock()
            .unwrap()
            .execute(
                "INSERT INTO rate_definitions(entity_id,id) VALUES (?1,?2) ON CONFLICT DO NOTHING",
                params![entity_id, rate.id.as_ref()],
            )
            .map_err(|e| StorageError::DatabaseError(e.to_string()))?;
        Ok(())
    }

    fn set_rate(&self, entity_id: &str, command: &SetRateCommand) -> Result<(), StorageError> {
        let _session = self.session.lock();
        self.require_entity(entity_id)?;
        let conn = self.conn.lock().unwrap();
        let changed = conn
            .execute(
                "INSERT OR REPLACE INTO rates (id, date, value, entity_id)
             SELECT id, ?2, ?3, entity_id FROM rate_definitions WHERE id=?1 AND entity_id=?4",
                params![
                    command.id.as_ref(),
                    date_to_str(command.date),
                    command.rate.to_string(),
                    entity_id
                ],
            )
            .map_err(|e| StorageError::DatabaseError(e.to_string()))?;
        if changed == 0 {
            return Err(StorageError::RateNotFound(command.id.to_string()));
        }
        Ok(())
    }

    fn get_rate(&self, entity_id: &str, id: &str, date: Date) -> Result<Decimal, StorageError> {
        let _session = self.session.lock();
        let conn = self.conn.lock().unwrap();
        let result: Result<Option<String>, _> = conn.query_row(
            "SELECT (SELECT value FROM rates WHERE entity_id = ?1 AND id = ?2 AND date <= ?3 ORDER BY date DESC LIMIT 1) FROM rate_definitions WHERE entity_id=?1 AND id=?2",
            params![entity_id, id, date_to_str(date)],
            |row| row.get(0),
        );
        match result {
            Ok(Some(val)) => Decimal::from_str(&val)
                .map_err(|e| StorageError::DatabaseError(format!("Invalid decimal: {}", e))),
            Ok(None) => Err(StorageError::NoRateFound),
            Err(rusqlite::Error::QueryReturnedNoRows) => {
                Err(StorageError::RateNotFound(id.to_string()))
            }
            Err(e) => Err(StorageError::DatabaseError(e.to_string())),
        }
    }

    fn post_journal(&self, posting: dblentry_core::sale::Posting<'_>) -> Result<(), StorageError> {
        let (entity_id, command) = posting.details(self)?;
        let _session = self.session.lock();
        self.require_entity(entity_id)?;
        command.validate_balance()?;
        command
            .validate_unit_accounts(|id| Ok(self.try_get_unit_rate_id(entity_id, id)?.is_some()))?;
        let mut connection = self.conn.lock().unwrap();
        // rusqlite rolls an unreleased savepoint back on drop, even for
        // direct calls without a surrounding script.
        let conn = connection
            .savepoint()
            .map_err(|e| StorageError::DatabaseError(e.to_string()))?;
        let jid = Uuid::new_v4().to_string();
        let seq = Self::next_sequence(&conn)?;
        let date_str = date_to_str(command.date);
        let now = OffsetDateTime::now_utc().to_string();

        conn.execute(
            "INSERT INTO journals (id, sequence, date, description, amount, created_at, entity_id) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![jid, seq, date_str, command.description.as_ref(), command.amount.to_string(), now, entity_id],
        ).map_err(|e| StorageError::DatabaseError(e.to_string()))?;

        // Insert journal dimensions
        for (k, v) in &command.dimensions {
            let (kind, dim_val) = encode(v)?;
            conn.execute(
                "INSERT INTO journal_dimensions (journal_id, dimension_key, dimension_value, dimension_type) VALUES (?1, ?2, ?3, ?4)",
                params![jid, k.as_ref(), dim_val, kind],
            ).map_err(|e| StorageError::DatabaseError(e.to_string()))?;
        }

        // Look up account types for sign adjustment
        for entry in &command.ledger_entries {
            let account_id = entry.account_id();
            // Get account type for sign convention
            let (acct_type_str, unit_rate_id, last_change): (String, Option<String>, Option<String>) = conn
                .query_row(
                    "SELECT account_type, unit_rate_id, last_lot_change FROM accounts WHERE entity_id = ?1 AND id = ?2",
                    params![entity_id, account_id.as_ref()],
                    |row| Ok((row.get(0)?,row.get(1)?,row.get(2)?)),
                )
                .map_err(|e| match e {
                    rusqlite::Error::QueryReturnedNoRows => {
                        StorageError::AccountNotFound(account_id.to_string())
                    }
                    _ => StorageError::DatabaseError(e.to_string()),
                })?;

            let acct_type = str_to_account_type(&acct_type_str);
            let signed_amount = entry.signed_amount(&acct_type);

            conn.execute(
                "INSERT INTO ledger_entries (journal_id, account_id, date, amount, entity_id) VALUES (?1, ?2, ?3, ?4, ?5)",
                params![jid, account_id.as_ref(), date_str, signed_amount.to_string(), entity_id],
            ).map_err(|e| StorageError::DatabaseError(e.to_string()))?;

            let le_id = conn.last_insert_rowid();

            // Copy dimensions to ledger entry
            for (k, v) in &command.dimensions {
                let (kind, dim_val) = encode(v)?;
                conn.execute(
                    "INSERT INTO ledger_entry_dimensions (ledger_entry_id, dimension_key, dimension_value, dimension_type) VALUES (?1, ?2, ?3, ?4)",
                    params![le_id, k.as_ref(), dim_val, kind],
                ).map_err(|e| StorageError::DatabaseError(e.to_string()))?;
            }

            if unit_rate_id.is_none() {
                continue;
            }
            match posting.lot_action(entry)? {
                None => {}
                Some(LotAction::Purchase {
                    units: unit_count,
                    cost: amount,
                    price: cost_per_unit,
                }) => {
                    if last_change
                        .as_deref()
                        .is_some_and(|day| day > date_str.as_str())
                    {
                        return Err(StorageError::Other(
                            "Cannot backdate a purchase across a later lot change".into(),
                        ));
                    }
                    conn.execute(
                        "INSERT INTO lots (account_id, date, units_remaining, cost_per_unit, journal_id, entity_id, remaining_cost) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                        params![account_id.as_ref(), date_str, unit_count.to_string(), cost_per_unit.to_string(), jid, entity_id, amount.to_string()],
                    ).map_err(|e| StorageError::DatabaseError(e.to_string()))?;

                    let lot_id = conn.last_insert_rowid();
                    for (k, v) in &command.dimensions {
                        let (kind, dim_val) = encode(v)?;
                        conn.execute(
                            "INSERT INTO lot_dimensions (lot_id, dimension_key, dimension_value, dimension_type) VALUES (?1, ?2, ?3, ?4)",
                            params![lot_id, k.as_ref(), dim_val, kind],
                        ).map_err(|e| StorageError::DatabaseError(e.to_string()))?;
                    }
                }
                Some(LotAction::Deplete {
                    units,
                    method,
                    amount,
                }) => {
                    let sale = inventory::deplete_selected(
                        &conn,
                        entity_id,
                        account_id,
                        Some(command.date),
                        units,
                        &method,
                        &command.dimensions,
                    )?;
                    sale.validate_credit(amount, &command.dimensions)?;
                }
            }
        }

        conn.commit()
            .map_err(|e| StorageError::DatabaseError(e.to_string()))
    }

    fn report_balances(
        &self,
        entity_id: &str,
        from: Option<Date>,
        to: Date,
    ) -> Result<Vec<dblentry_core::TrialBalanceItem>, StorageError> {
        if from.is_some_and(|start| start > to) {
            return Err(StorageError::Other("report end precedes start".into()));
        }
        let _session = self.session.lock();
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn
            .prepare(
                "SELECT a.id, a.account_type, decimal_sum(COALESCE(e.amount,'0'))
             FROM accounts a LEFT JOIN ledger_entries e
               ON e.entity_id = a.entity_id AND e.account_id = a.id
              AND e.date <= ?2 AND (?3 IS NULL OR e.date >= ?3)
             WHERE a.entity_id = ?1 AND (?3 IS NULL OR a.account_type IN ('INCOME','EXPENSE'))
             GROUP BY a.id, a.account_type ORDER BY a.id",
            )
            .map_err(|e| StorageError::DatabaseError(e.to_string()))?;
        let mut rows = stmt
            .query(params![entity_id, date_to_str(to), from.map(date_to_str)])
            .map_err(|e| StorageError::DatabaseError(e.to_string()))?;
        let mut items = Vec::new();
        while let Some(row) = rows
            .next()
            .map_err(|e| StorageError::DatabaseError(e.to_string()))?
        {
            let read = |i| {
                row.get::<_, String>(i)
                    .map_err(|e| StorageError::DatabaseError(e.to_string()))
            };
            items.push(dblentry_core::TrialBalanceItem {
                is_net_income: false,
                account_id: read(0)?.into(),
                account_type: str_to_account_type(&read(1)?),
                balance: decimal_value(&read(2)?)?,
            });
        }
        Ok(items)
    }

    fn get_balance(
        &self,
        entity_id: &str,
        account_id: &str,
        date: Date,
        dimension: Option<&(Arc<str>, Arc<DataValue>)>,
    ) -> Result<Decimal, StorageError> {
        let _session = self.session.lock();
        let conn = self.conn.lock().unwrap();

        // Verify account exists
        let exists: bool = conn
            .query_row(
                "SELECT COUNT(*) > 0 FROM accounts WHERE entity_id = ?1 AND id = ?2",
                params![entity_id, account_id],
                |row| row.get(0),
            )
            .map_err(|e| StorageError::DatabaseError(e.to_string()))?;
        if !exists {
            return Err(StorageError::AccountNotFound(account_id.to_string()));
        }

        let date_str = date_to_str(date);

        let total: Decimal = match dimension {
            Some((dim_key, dim_val)) => {
                let (kind, dim_val_str) = encode(dim_val)?;
                let mut stmt = conn.prepare(
                    "SELECT decimal_sum(le.amount)
                     FROM ledger_entries le
                     JOIN ledger_entry_dimensions led ON led.ledger_entry_id = le.id
                     WHERE le.entity_id = ?1 AND le.account_id = ?2 AND le.date <= ?3
                       AND led.dimension_key = ?4 AND led.dimension_type = ?6 AND (led.dimension_value = ?5 OR led.dimension_type='string' AND instr(led.dimension_value, ?5 || '/') = 1)"
                ).map_err(|e| StorageError::DatabaseError(e.to_string()))?;
                let val: String = stmt
                    .query_row(
                        params![
                            entity_id,
                            account_id,
                            date_str,
                            dim_key.as_ref(),
                            dim_val_str,
                            kind
                        ],
                        |row| row.get(0),
                    )
                    .map_err(|e| StorageError::DatabaseError(e.to_string()))?;
                decimal_value(&val)?
            }
            None => {
                let mut stmt = conn
                    .prepare(
                        "SELECT decimal_sum(le.amount)
                     FROM ledger_entries le
                     WHERE le.entity_id = ?1 AND le.account_id = ?2 AND le.date <= ?3",
                    )
                    .map_err(|e| StorageError::DatabaseError(e.to_string()))?;
                let val: String = stmt
                    .query_row(params![entity_id, account_id, date_str], |row| row.get(0))
                    .map_err(|e| StorageError::DatabaseError(e.to_string()))?;
                decimal_value(&val)?
            }
        };

        Ok(total)
    }

    fn get_statement(
        &self,
        entity_id: &str,
        account_id: &str,
        from: Bound<Date>,
        to: Bound<Date>,
        dimension: Option<&(Arc<str>, Arc<DataValue>)>,
    ) -> Result<DataValue, StorageError> {
        dblentry_core::storage::validate_statement_range(from, to)?;
        let _session = self.session.lock();
        let conn = self.conn.lock().unwrap();

        // Verify account exists
        let exists: bool = conn
            .query_row(
                "SELECT COUNT(*) > 0 FROM accounts WHERE entity_id = ?1 AND id = ?2",
                params![entity_id, account_id],
                |row| row.get(0),
            )
            .map_err(|e| StorageError::DatabaseError(e.to_string()))?;
        if !exists {
            return Err(StorageError::AccountNotFound(account_id.to_string()));
        }

        // Get the opening balance
        let balance_date = match from {
            Bound::Included(d) => d.previous_day().unwrap_or(d),
            Bound::Excluded(d) => d,
            Bound::Unbounded => Date::MIN,
        };

        // Build date range conditions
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

        // Calculate opening balance
        let mut opening_balance = match dimension {
            Some((dim_key, dim_val)) => {
                let (kind, dim_val_str) = encode(dim_val)?;
                let val: String = conn.query_row(
                    "SELECT decimal_sum(le.amount)
                     FROM ledger_entries le
                     JOIN ledger_entry_dimensions led ON led.ledger_entry_id = le.id
                     WHERE le.entity_id = ?1 AND le.account_id = ?2 AND le.date <= ?3
                       AND led.dimension_key = ?4 AND led.dimension_type = ?6 AND (led.dimension_value = ?5 OR led.dimension_type='string' AND instr(led.dimension_value, ?5 || '/') = 1)",
                    params![entity_id, account_id, date_to_str(balance_date), dim_key.as_ref(), dim_val_str, kind],
                    |row| row.get(0),
                ).map_err(|e| StorageError::DatabaseError(e.to_string()))?;
                decimal_value(&val)?
            }
            None => {
                let val: String = conn
                    .query_row(
                        "SELECT decimal_sum(le.amount)
                     FROM ledger_entries le
                     WHERE le.entity_id = ?1 AND le.account_id = ?2 AND le.date <= ?3",
                        params![entity_id, account_id, date_to_str(balance_date)],
                        |row| row.get(0),
                    )
                    .map_err(|e| StorageError::DatabaseError(e.to_string()))?;
                decimal_value(&val)?
            }
        };

        // Fetch entries in the date range
        let query = match dimension {
            Some(_) => format!(
                "SELECT le.journal_id, le.date, j.description, le.amount
                 FROM ledger_entries le
                 JOIN journals j ON j.id = le.journal_id
                 JOIN ledger_entry_dimensions led ON led.ledger_entry_id = le.id
                 WHERE le.entity_id = ?1 AND le.account_id = ?2 AND le.date {} ?3 AND le.date {} ?4
                   AND led.dimension_key = ?5 AND led.dimension_type = ?7 AND (led.dimension_value = ?6 OR led.dimension_type='string' AND instr(led.dimension_value, ?6 || '/') = 1)
                 ORDER BY le.date, le.id",
                from_op, to_op
            ),
            None => format!(
                "SELECT le.journal_id, le.date, j.description, le.amount
                 FROM ledger_entries le
                 JOIN journals j ON j.id = le.journal_id
                 WHERE le.entity_id = ?1 AND le.account_id = ?2 AND le.date {} ?3 AND le.date {} ?4
                 ORDER BY le.date, le.id",
                from_op, to_op
            ),
        };

        let mut stmt = conn
            .prepare(&query)
            .map_err(|e| StorageError::DatabaseError(e.to_string()))?;

        let row_mapper =
            |row: &rusqlite::Row| -> rusqlite::Result<(String, String, String, String)> {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
            };

        let rows: Vec<(String, String, String, String)> = match dimension {
            Some((dim_key, dim_val)) => {
                let (kind, dim_val_str) = encode(dim_val)?;
                stmt.query_map(
                    params![
                        entity_id,
                        account_id,
                        from_str,
                        to_str,
                        dim_key.as_ref(),
                        dim_val_str,
                        kind
                    ],
                    row_mapper,
                )
                .map_err(|e| StorageError::DatabaseError(e.to_string()))?
                .collect::<Result<Vec<_>, _>>()
                .map_err(|e| StorageError::DatabaseError(e.to_string()))?
            }
            None => stmt
                .query_map(params![entity_id, account_id, from_str, to_str], row_mapper)
                .map_err(|e| StorageError::DatabaseError(e.to_string()))?
                .collect::<Result<Vec<_>, _>>()
                .map_err(|e| StorageError::DatabaseError(e.to_string()))?,
        };

        let mut result = Vec::new();
        for (jid_str, date_str_row, desc, amt_str) in rows {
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
        let _session = self.session.lock();
        self.try_get_unit_rate_id(entity_id, account_id)?;
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn
            .prepare(
                "SELECT led.dimension_value, max(le.date, ?4), decimal_sum(le.amount), led.dimension_type
             FROM ledger_entries le
             JOIN ledger_entry_dimensions led ON led.ledger_entry_id = le.id
             WHERE le.entity_id = ?1 AND le.account_id = ?2 AND led.dimension_key = ?3
               AND le.date <= ?5
             GROUP BY 1, 2, 4",
            )
            .map_err(|e| StorageError::DatabaseError(e.to_string()))?;
        let rows = stmt
            .query_map(
                params![
                    entity_id,
                    account_id,
                    dimension_key,
                    date_to_str(from),
                    date_to_str(to)
                ],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, String>(3)?,
                    ))
                },
            )
            .map_err(|e| StorageError::DatabaseError(e.to_string()))?;
        let mut movements = AccrualMovements::new();
        for row in rows {
            let (value, day, amount, kind) =
                row.map_err(|e| StorageError::DatabaseError(e.to_string()))?;
            let key = decode(&kind, &value)?;
            movements
                .entry(str_to_date(&day))
                .or_default()
                .insert(key, decimal_value(&amount)?);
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
        let _session = self.session.lock();
        let conn = self.conn.lock().unwrap();

        let mut stmt = conn
            .prepare(
                "SELECT DISTINCT led.dimension_value,led.dimension_type
             FROM ledger_entries le
             JOIN ledger_entry_dimensions led ON led.ledger_entry_id = le.id
             WHERE le.entity_id = ?1 AND le.account_id = ?2 AND led.dimension_key = ?3
               AND le.date >= ?4 AND le.date <= ?5",
            )
            .map_err(|e| StorageError::DatabaseError(e.to_string()))?;

        let rows = stmt
            .query_map(
                params![
                    entity_id,
                    account_id,
                    dimension_key.as_ref(),
                    date_to_str(from),
                    date_to_str(to)
                ],
                |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
            )
            .map_err(|e| StorageError::DatabaseError(e.to_string()))?;

        let mut result = HashSet::new();
        for row in rows {
            let (val, kind) = row.map_err(|e| StorageError::DatabaseError(e.to_string()))?;
            result.insert(decode(&kind, &val)?);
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
        let _session = self.session.lock();
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn
            .prepare("SELECT id, account_type FROM accounts WHERE entity_id = ?1 ORDER BY id")
            .map_err(|e| StorageError::DatabaseError(e.to_string()))?;
        let rows = stmt
            .query_map(params![entity_id], |row| {
                let id: String = row.get(0)?;
                let at: String = row.get(1)?;
                Ok((id, at))
            })
            .map_err(|e| StorageError::DatabaseError(e.to_string()))?;

        let mut result = Vec::new();
        for row in rows {
            let (id, at) = row.map_err(|e| StorageError::DatabaseError(e.to_string()))?;
            result.push((Arc::from(id.as_str()), str_to_account_type(&at)));
        }
        Ok(result)
    }

    fn list_rates(&self, entity_id: &str) -> Vec<Arc<str>> {
        self.try_list_rates(entity_id).unwrap_or_default()
    }

    fn try_list_rates(&self, entity_id: &str) -> Result<Vec<Arc<str>>, StorageError> {
        let _session = self.session.lock();
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn
            .prepare("SELECT id FROM rate_definitions WHERE entity_id = ?1 ORDER BY id")
            .map_err(|e| StorageError::DatabaseError(e.to_string()))?;
        let rows = stmt
            .query_map(params![entity_id], |row| {
                let id: String = row.get(0)?;
                Ok(id)
            })
            .map_err(|e| StorageError::DatabaseError(e.to_string()))?;

        rows.map(|id| {
            id.map(Arc::from)
                .map_err(|e| StorageError::DatabaseError(e.to_string()))
        })
        .collect()
    }

    fn is_current_transaction(&self, id: TransactionId) -> bool {
        let _session = self.session.lock();
        self.transaction_stack().is_current(id)
    }

    fn begin_transaction(&self) -> Result<TransactionId, StorageError> {
        let _session = self.session.lock();
        self.transaction_stack()
            .begin(|sql| self.execute_boundary(sql))
    }

    fn commit_transaction(&self, tx_id: TransactionId) -> Result<(), StorageError> {
        let _session = self.session.lock();
        self.transaction_stack()
            .finish(tx_id, true, |sql| self.execute_boundary(sql))
    }

    fn rollback_transaction(&self, tx_id: TransactionId) -> Result<(), StorageError> {
        let _session = self.session.lock();
        self.transaction_stack()
            .finish(tx_id, false, |sql| self.execute_boundary(sql))
    }

    fn get_lots(
        &self,
        entity_id: &str,
        account_id: &str,
        dimension: Option<&(Arc<str>, Arc<DataValue>)>,
    ) -> Result<Vec<LotItem>, StorageError> {
        self.get_lots_at(entity_id, account_id, Date::MAX, dimension)
    }

    fn get_lots_at(
        &self,
        entity_id: &str,
        account_id: &str,
        date: Date,
        dimension: Option<&(Arc<str>, Arc<DataValue>)>,
    ) -> Result<Vec<LotItem>, StorageError> {
        let _session = self.session.lock();
        if self.try_get_unit_rate_id(entity_id, account_id)?.is_none() {
            return Err(StorageError::Other(format!(
                "Account @{account_id} is not a unit account"
            )));
        }
        let conn = self.conn.lock().unwrap();

        inventory::read_lots(&conn, entity_id, account_id, date, dimension)
    }

    fn get_total_units(
        &self,
        entity_id: &str,
        account_id: &str,
        dimension: Option<&(Arc<str>, Arc<DataValue>)>,
    ) -> Result<Decimal, StorageError> {
        self.get_total_units_at(entity_id, account_id, Date::MAX, dimension)
    }

    fn get_total_units_at(
        &self,
        entity_id: &str,
        account_id: &str,
        date: Date,
        dimension: Option<&(Arc<str>, Arc<DataValue>)>,
    ) -> Result<Decimal, StorageError> {
        let _session = self.session.lock();
        if self.try_get_unit_rate_id(entity_id, account_id)?.is_none() {
            return Err(StorageError::Other(format!(
                "Account @{account_id} is not a unit account"
            )));
        }
        let conn = self.conn.lock().unwrap();

        inventory::read_units(&conn, entity_id, account_id, date, dimension)
    }

    fn deplete_lots(
        &self,
        entity_id: &str,
        account_id: &str,
        units: Decimal,
        method: &CostMethod,
        dimensions: &BTreeMap<Arc<str>, Arc<DataValue>>,
    ) -> Result<Decimal, StorageError> {
        self.deplete_lots_at(entity_id, account_id, None, units, method, dimensions)
    }

    fn deplete_with_allocations(
        &self,
        entity_id: &str,
        account_id: &str,
        date: Option<Date>,
        units: Decimal,
        method: &CostMethod,
        dimensions: &BTreeMap<Arc<str>, Arc<DataValue>>,
    ) -> Result<dblentry_core::depletion::Sale, StorageError> {
        let _session = self.session.lock();
        self.require_entity(entity_id)?;
        let mut connection = self.conn.lock().unwrap();
        let tx = connection
            .savepoint()
            .map_err(|e| StorageError::DatabaseError(e.to_string()))?;
        let cost = inventory::deplete_selected(
            &tx, entity_id, account_id, date, units, method, dimensions,
        )?;
        tx.commit()
            .map_err(|e| StorageError::DatabaseError(e.to_string()))?;
        Ok(cost)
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
        self.split_lots_at(entity_id, account_id, None, new_units, old_units, dimension)
    }

    fn split_lots_at(
        &self,
        entity_id: &str,
        account_id: &str,
        date: Option<Date>,
        new_units: Decimal,
        old_units: Decimal,
        dimension: Option<&(Arc<str>, Arc<DataValue>)>,
    ) -> Result<(), StorageError> {
        let ratio = SplitRatio::new(new_units, old_units)?;
        let filters = dimension.cloned().into_iter().collect();
        let _session = self.session.lock();
        self.require_entity(entity_id)?;
        if self.try_get_unit_rate_id(entity_id, account_id)?.is_none() {
            return Err(StorageError::Other(format!(
                "Account @{account_id} is not a unit account"
            )));
        }
        let mut conn = self.conn.lock().unwrap();
        let tx = conn
            .savepoint()
            .map_err(|e| StorageError::DatabaseError(e.to_string()))?;
        let lots = inventory::selected_lots(&tx, entity_id, account_id, date, &filters)?;
        if !lots.is_empty() {
            inventory::mark_change(&tx, entity_id, account_id, date)?;
        }
        for (id, holding, price) in lots {
            // Materialize legacy basis before rounding the new unit price.
            let cost = holding.total(price)?;
            let units = ratio.units(holding.units)?;
            let price = ratio.price(price)?;
            inventory::remember(&tx, id, date)?;
            tx.execute(
                "UPDATE lots SET units_remaining=?1,cost_per_unit=?2,remaining_cost=?3 WHERE id=?4",
                params![units.to_string(), price.to_string(), cost.to_string(), id],
            )
            .map_err(|e| StorageError::DatabaseError(e.to_string()))?;
        }
        tx.commit()
            .map_err(|e| StorageError::DatabaseError(e.to_string()))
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
        let _session = self.session.lock();
        let conn = self.conn.lock().unwrap();
        let result: Result<Option<String>, _> = conn.query_row(
            "SELECT unit_rate_id FROM accounts WHERE entity_id = ?1 AND id = ?2",
            params![entity_id, account_id],
            |row| row.get(0),
        );
        match result {
            Ok(id) => Ok(id.map(Arc::from)),
            Err(rusqlite::Error::QueryReturnedNoRows) => {
                Err(StorageError::AccountNotFound(account_id.into()))
            }
            Err(e) => Err(StorageError::DatabaseError(e.to_string())),
        }
    }

    fn is_unit_account(&self, entity_id: &str, account_id: &str) -> bool {
        self.get_unit_rate_id(entity_id, account_id).is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use dblentry_core::{CreateJournalCommand, LedgerEntryCommand};
    use std::collections::BTreeMap;

    #[test]
    fn sqlite_split_preserves_legacy_basis() {
        let store = SqliteStorage::new(":memory:").unwrap();
        store
            .create_account(
                "default",
                &AccountExpression {
                    id: "fund".into(),
                    account_type: AccountType::Asset,
                    unit_rate_id: Some("Price".into()),
                },
            )
            .unwrap();
        store
            .conn
            .lock()
            .unwrap()
            .execute_batch(
                "INSERT INTO lots
            (account_id,date,units_remaining,cost_per_unit,journal_id,entity_id)
            VALUES ('fund','2024-01-01','1','1','old','default')",
            )
            .unwrap();
        let day = Date::from_calendar_date(2024, Month::February, 1).unwrap();
        store
            .split_lots_at("default", "fund", Some(day), 3.into(), 1.into(), None)
            .unwrap();
        assert_eq!(
            store.get_lots_at("default", "fund", day, None).unwrap()[0].total_cost,
            Decimal::ONE
        );
        let basis = store
            .deplete_lots_at(
                "default",
                "fund",
                Some(day),
                3.into(),
                &CostMethod::Fifo,
                &Default::default(),
            )
            .unwrap();
        assert_eq!(basis, Decimal::ONE);
    }

    #[test]
    fn upgrades_old_lots_without_rewriting_history() {
        let path = std::env::temp_dir().join(format!("legacy-{}.db", uuid::Uuid::new_v4()));
        Connection::open(&path)
            .unwrap()
            .execute_batch(
                "
            CREATE TABLE lots (id INTEGER PRIMARY KEY, account_id TEXT, date TEXT,
                units_remaining TEXT, cost_per_unit TEXT, journal_id TEXT, entity_id TEXT);
            INSERT INTO lots VALUES (1,'fund','2024-01-01','2','15','old','default');
        ",
            )
            .unwrap();
        let db = path.to_str().unwrap();
        {
            let store = SqliteStorage::new(db).unwrap();
            // The legacy lot belongs to an existing unit account.
            store
                .create_account(
                    "default",
                    &AccountExpression {
                        id: "fund".into(),
                        account_type: AccountType::Asset,
                        unit_rate_id: Some("Price".into()),
                    },
                )
                .unwrap();
            assert_eq!(
                store.get_lots("default", "fund", None).unwrap()[0].total_cost,
                Decimal::from(30)
            );
            assert_eq!(
                store
                    .deplete_lots(
                        "default",
                        "fund",
                        Decimal::ONE,
                        &CostMethod::Average,
                        &BTreeMap::new()
                    )
                    .unwrap(),
                Decimal::from(15)
            );
        }
        let lots = SqliteStorage::new(db)
            .unwrap()
            .get_lots("default", "fund", None)
            .unwrap();
        assert_eq!(lots[0].total_cost, Decimal::from(15));
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn only_the_final_aggregate_must_fit_in_decimal() {
        let store = SqliteStorage::new(":memory:").unwrap();
        for (id, account_type) in [
            ("bank", AccountType::Asset),
            ("equity", AccountType::Equity),
        ] {
            store
                .create_account(
                    "default",
                    &AccountExpression {
                        id: Arc::from(id),
                        account_type,
                        unit_rate_id: None,
                    },
                )
                .unwrap();
        }
        let start = Date::from_calendar_date(2024, Month::January, 1).unwrap();
        for (day, amount) in [
            Decimal::MAX,
            Decimal::ONE,
            Decimal::NEGATIVE_ONE,
            Decimal::ZERO,
        ]
        .into_iter()
        .enumerate()
        {
            store
                .create_journal(
                    "default",
                    &CreateJournalCommand {
                        date: start + time::Duration::days(day as i64),
                        description: Arc::from("Boundary"),
                        amount,
                        ledger_entries: vec![
                            LedgerEntryCommand::Debit {
                                account_id: Arc::from("bank"),
                                amount,
                                units: None,
                            },
                            LedgerEntryCommand::Credit {
                                account_id: Arc::from("equity"),
                                amount,
                                units: None,
                            },
                        ],
                        dimensions: BTreeMap::new(),
                    },
                )
                .unwrap();
        }
        let overflow = start.next_day().unwrap();
        assert!(store
            .get_balance("default", "bank", overflow, None)
            .is_err());
        let restored = overflow.next_day().unwrap();
        assert_eq!(
            store
                .get_balance("default", "bank", restored, None)
                .unwrap(),
            Decimal::MAX
        );
        let stmt = store
            .get_statement(
                "default",
                "bank",
                Bound::Excluded(restored),
                Bound::Unbounded,
                None,
            )
            .unwrap();
        let DataValue::Statement(rows) = stmt else {
            panic!("expected statement")
        };
        assert_eq!(rows[0].balance, Decimal::MAX);
    }

    #[test]
    fn test_sqlite_basic_operations() {
        let storage = SqliteStorage::new(":memory:").unwrap();

        // Create accounts
        storage
            .create_account(
                "default",
                &AccountExpression {
                    id: Arc::from("bank"),
                    account_type: AccountType::Asset,
                    unit_rate_id: None,
                },
            )
            .unwrap();
        storage
            .create_account(
                "default",
                &AccountExpression {
                    id: Arc::from("equity"),
                    account_type: AccountType::Equity,
                    unit_rate_id: None,
                },
            )
            .unwrap();

        // Create journal
        let date = Date::from_calendar_date(2023, Month::January, 1).unwrap();
        let cmd = CreateJournalCommand {
            date,
            description: Arc::from("Investment"),
            amount: Decimal::from(1000),
            ledger_entries: vec![
                LedgerEntryCommand::Credit {
                    account_id: Arc::from("equity"),
                    amount: Decimal::from(1000),
                    units: None,
                },
                LedgerEntryCommand::Debit {
                    account_id: Arc::from("bank"),
                    amount: Decimal::from(1000),
                    units: None,
                },
            ],
            dimensions: BTreeMap::new(),
        };
        storage.create_journal("default", &cmd).unwrap();

        // Check balance
        let bal = storage.get_balance("default", "bank", date, None).unwrap();
        assert_eq!(bal, Decimal::from(1000));

        let eq_bal = storage
            .get_balance("default", "equity", date, None)
            .unwrap();
        assert_eq!(eq_bal, Decimal::from(1000));
    }

    #[test]
    fn test_sqlite_transaction_rollback() {
        let storage = SqliteStorage::new(":memory:").unwrap();

        storage
            .create_account(
                "default",
                &AccountExpression {
                    id: Arc::from("bank"),
                    account_type: AccountType::Asset,
                    unit_rate_id: None,
                },
            )
            .unwrap();
        storage
            .create_account(
                "default",
                &AccountExpression {
                    id: Arc::from("equity"),
                    account_type: AccountType::Equity,
                    unit_rate_id: None,
                },
            )
            .unwrap();

        let date = Date::from_calendar_date(2023, Month::January, 1).unwrap();

        let tx_id = storage.begin_transaction().unwrap();
        storage
            .create_journal(
                "default",
                &CreateJournalCommand {
                    date,
                    description: Arc::from("Test"),
                    amount: Decimal::from(500),
                    ledger_entries: vec![
                        LedgerEntryCommand::Credit {
                            account_id: Arc::from("equity"),
                            amount: Decimal::from(500),
                            units: None,
                        },
                        LedgerEntryCommand::Debit {
                            account_id: Arc::from("bank"),
                            amount: Decimal::from(500),
                            units: None,
                        },
                    ],
                    dimensions: BTreeMap::new(),
                },
            )
            .unwrap();
        storage.rollback_transaction(tx_id).unwrap();

        let bal = storage.get_balance("default", "bank", date, None).unwrap();
        assert_eq!(bal, Decimal::ZERO, "Balance should be 0 after rollback");
    }
}
