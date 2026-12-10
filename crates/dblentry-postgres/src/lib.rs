use std::{
    collections::{BTreeMap, HashSet},
    ops::Bound,
    str::FromStr,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, Mutex,
    },
};

use postgres::{Client, NoTls};
use rust_decimal::Decimal;
use time::{Date, Month, OffsetDateTime};
use uuid::Uuid;

use dblentry_core::{
    AccountExpression, AccountType, CostMethod, CreateJournalCommand, CreateRateCommand, DataValue,
    FencingToken, IdempotencyClaim, LedgerEntryCommand, LotItem, SetRateCommand, StatementTxn,
    StorageBackend, StorageError, TransactionId, TxGate,
};

pub struct PostgresStorage {
    tx_gate: TxGate,
    client: Mutex<Option<Client>>,
    tx_counter: AtomicU64,
}

impl PostgresStorage {
    pub fn new(connection_string: &str) -> Result<Self, StorageError> {
        let client = Client::connect(connection_string, NoTls).map_err(|e| {
            StorageError::DatabaseError(format!("PostgreSQL connection failed: {}", e))
        })?;

        let storage = Self {
            tx_gate: TxGate::new(),
            client: Mutex::new(Some(client)),
            tx_counter: AtomicU64::new(1),
        };
        storage.init_schema()?;
        Ok(storage)
    }

    fn lock_client(&self) -> Result<std::sync::MutexGuard<'_, Option<Client>>, StorageError> {
        let guard = self.client.lock().unwrap_or_else(|e| e.into_inner());
        if guard.is_none() {
            return Err(StorageError::DatabaseError(
                "PostgreSQL connection invalidated after failed transaction rollback".to_string(),
            ));
        }
        Ok(guard)
    }

    fn init_schema(&self) -> Result<(), StorageError> {
        let mut client_guard = self.lock_client()?;
        let client = client_guard.as_mut().unwrap();
        client
            .batch_execute(
                "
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

            CREATE TABLE IF NOT EXISTS idempotency_token_seq (
                id INTEGER PRIMARY KEY CHECK (id = 1),
                value BIGINT NOT NULL
            );

            INSERT INTO idempotency_token_seq (id, value) VALUES (1, 0)
                ON CONFLICT (id) DO NOTHING;

            CREATE TABLE IF NOT EXISTS idempotency_keys (
                key TEXT PRIMARY KEY,
                status TEXT NOT NULL,
                fencing_token BIGINT NOT NULL,
                lease_until_ms BIGINT NOT NULL,
                response_body TEXT NOT NULL DEFAULT '',
                status_code INTEGER NOT NULL DEFAULT 0,
                created_at_ms BIGINT NOT NULL
            );
            ",
            )
            .map_err(|e| StorageError::DatabaseError(e.to_string()))?;
        Ok(())
    }

    fn next_sequence(client: &mut Client) -> Result<u64, StorageError> {
        client
            .execute(
                "UPDATE sequence_counter SET value = value + 1 WHERE id = 1",
                &[],
            )
            .map_err(|e| StorageError::DatabaseError(e.to_string()))?;
        let row = client
            .query_one("SELECT value FROM sequence_counter WHERE id = 1", &[])
            .map_err(|e| StorageError::DatabaseError(e.to_string()))?;
        let seq: i64 = row.get(0);
        Ok(seq as u64)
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
    fn create_entity(&self, entity_id: &str) -> Result<(), StorageError> {
        let _guard = self.tx_gate.operation_guard();
        let mut client_guard = self.lock_client()?;
        let client = client_guard.as_mut().unwrap();
        client
            .execute(
                "INSERT INTO entities (id) VALUES ($1) ON CONFLICT (id) DO NOTHING",
                &[&entity_id],
            )
            .map_err(|e| StorageError::DatabaseError(e.to_string()))?;
        Ok(())
    }

    fn list_entities(&self) -> Vec<Arc<str>> {
        let _guard = self.tx_gate.operation_guard();
        let mut client_guard = self.client.lock().unwrap_or_else(|e| e.into_inner());
        let Some(client) = client_guard.as_mut() else {
            return Vec::new();
        };
        let rows = client
            .query("SELECT id FROM entities ORDER BY id", &[])
            .unwrap_or_default();
        rows.iter()
            .map(|row| {
                let id: String = row.get(0);
                Arc::from(id.as_str())
            })
            .collect()
    }

    fn entity_exists(&self, entity_id: &str) -> bool {
        let _guard = self.tx_gate.operation_guard();
        let mut client_guard = self.client.lock().unwrap_or_else(|e| e.into_inner());
        let Some(client) = client_guard.as_mut() else {
            return false;
        };
        let result = client.query_one(
            "SELECT COUNT(*) > 0 FROM entities WHERE id = $1",
            &[&entity_id],
        );
        match result {
            Ok(row) => row.get(0),
            Err(_) => false,
        }
    }

    fn create_account(
        &self,
        entity_id: &str,
        account: &AccountExpression,
    ) -> Result<(), StorageError> {
        let _guard = self.tx_gate.operation_guard();
        let mut client_guard = self.lock_client()?;
        let client = client_guard.as_mut().unwrap();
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
        let _guard = self.tx_gate.operation_guard();
        let _client_guard = self.lock_client()?;
        // Rate creation is a no-op; rates are stored via set_rate
        Ok(())
    }

    fn set_rate(&self, entity_id: &str, command: &SetRateCommand) -> Result<(), StorageError> {
        let _guard = self.tx_gate.operation_guard();
        let mut client_guard = self.lock_client()?;
        let client = client_guard.as_mut().unwrap();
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
        let _guard = self.tx_gate.operation_guard();
        let mut client_guard = self.lock_client()?;
        let client = client_guard.as_mut().unwrap();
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
        let _guard = self.tx_gate.operation_guard();
        let mut client_guard = self.lock_client()?;
        let client = client_guard.as_mut().unwrap();
        let jid = Uuid::new_v4().to_string();
        let seq = Self::next_sequence(client)?;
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
                             ORDER BY date ASC, id ASC",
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
                }
            }
        }

        Ok(())
    }

    fn get_balance(
        &self,
        entity_id: &str,
        account_id: &str,
        date: Date,
        dimension: Option<&(Arc<str>, Arc<DataValue>)>,
    ) -> Result<Decimal, StorageError> {
        let _guard = self.tx_gate.operation_guard();
        let mut client_guard = self.lock_client()?;
        let client = client_guard.as_mut().unwrap();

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

        Decimal::from_str(&total_str)
            .map_err(|e| StorageError::DatabaseError(format!("Invalid decimal: {}", e)))
    }

    fn get_statement(
        &self,
        entity_id: &str,
        account_id: &str,
        from: Bound<Date>,
        to: Bound<Date>,
        dimension: Option<&(Arc<str>, Arc<DataValue>)>,
    ) -> Result<DataValue, StorageError> {
        let _guard = self.tx_gate.operation_guard();
        let mut client_guard = self.lock_client()?;
        let client = client_guard.as_mut().unwrap();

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
        let mut opening_balance = Decimal::from_str(&opening_str).unwrap_or(Decimal::ZERO);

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

            let amount = Decimal::from_str(&amt_str).unwrap_or(Decimal::ZERO);
            opening_balance += amount;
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

    fn get_dimension_values(
        &self,
        entity_id: &str,
        account_id: &str,
        dimension_key: Arc<str>,
        from: Date,
        to: Date,
    ) -> Result<HashSet<Arc<DataValue>>, StorageError> {
        let _guard = self.tx_gate.operation_guard();
        let mut client_guard = self.lock_client()?;
        let client = client_guard.as_mut().unwrap();

        let rows = client
            .query(
                "SELECT DISTINCT led.dimension_value
                 FROM ledger_entries le
                 JOIN ledger_entry_dimensions led ON led.ledger_entry_id = le.id
                 WHERE le.entity_id = $1 AND le.account_id = $2 AND led.dimension_key = $3
                   AND le.date >= $4 AND le.date <= $5",
                &[
                    &entity_id,
                    &account_id,
                    &dimension_key.as_ref(),
                    &date_to_str(from),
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
        let _guard = self.tx_gate.operation_guard();
        let mut client_guard = self.client.lock().unwrap_or_else(|e| e.into_inner());
        let Some(client) = client_guard.as_mut() else {
            return Vec::new();
        };
        let rows = client
            .query(
                "SELECT id, account_type FROM accounts WHERE entity_id = $1 ORDER BY id",
                &[&entity_id],
            )
            .unwrap_or_default();

        rows.iter()
            .map(|row| {
                let id: String = row.get(0);
                let at: String = row.get(1);
                (Arc::from(id.as_str()), str_to_account_type(&at))
            })
            .collect()
    }

    fn list_rates(&self, entity_id: &str) -> Vec<Arc<str>> {
        let _guard = self.tx_gate.operation_guard();
        let mut client_guard = self.client.lock().unwrap_or_else(|e| e.into_inner());
        let Some(client) = client_guard.as_mut() else {
            return Vec::new();
        };
        let rows = client
            .query(
                "SELECT DISTINCT id FROM rates WHERE entity_id = $1 ORDER BY id",
                &[&entity_id],
            )
            .unwrap_or_default();

        rows.iter()
            .map(|row| {
                let id: String = row.get(0);
                Arc::from(id.as_str())
            })
            .collect()
    }

    fn begin_transaction(&self) -> Result<TransactionId, StorageError> {
        let tx_id = self.tx_counter.fetch_add(1, Ordering::SeqCst);
        let depth = self.tx_gate.enter_transaction(tx_id);
        let sql = if depth == 1 {
            "BEGIN".to_string()
        } else {
            format!("SAVEPOINT dblentry_tx_{tx_id}")
        };
        let res = (|| -> Result<(), StorageError> {
            let mut client_guard = self.lock_client()?;
            let client = client_guard.as_mut().unwrap();
            client
                .batch_execute(&sql)
                .map_err(|e| StorageError::DatabaseError(e.to_string()))
        })();
        if let Err(e) = res {
            let _ = self.tx_gate.exit_transaction(tx_id);
            return Err(e);
        }
        tracing::debug!(tx_id, depth, "PostgreSQL transaction/savepoint started");
        Ok(tx_id)
    }

    fn commit_transaction(&self, tx_id: TransactionId) -> Result<(), StorageError> {
        let depth = self.tx_gate.verify_top(tx_id)?;
        let sql = if depth == 1 {
            "COMMIT".to_string()
        } else {
            format!("RELEASE SAVEPOINT dblentry_tx_{tx_id}")
        };
        {
            let mut client_guard = self.lock_client()?;
            let client = client_guard.as_mut().unwrap();
            // Retain ownership on failure so the caller can invoke
            // rollback_transaction(tx_id) cleanly.
            client
                .batch_execute(&sql)
                .map_err(|e| StorageError::DatabaseError(e.to_string()))?;
        }
        self.tx_gate.exit_transaction(tx_id)?;
        tracing::debug!(tx_id, depth, "PostgreSQL transaction/savepoint committed");
        Ok(())
    }

    fn rollback_transaction(&self, tx_id: TransactionId) -> Result<(), StorageError> {
        let depth = self.tx_gate.verify_top(tx_id)?;
        let sql = if depth == 1 {
            "ROLLBACK".to_string()
        } else {
            format!(
                "ROLLBACK TO SAVEPOINT dblentry_tx_{tx_id}; RELEASE SAVEPOINT dblentry_tx_{tx_id};"
            )
        };
        let res = {
            let mut client_guard = self.client.lock().unwrap_or_else(|e| e.into_inner());
            match client_guard.as_mut() {
                Some(client) => {
                    let sql_res = client
                        .batch_execute(&sql)
                        .map_err(|e| StorageError::DatabaseError(e.to_string()));
                    if sql_res.is_err() {
                        // Drop/close the client so PostgreSQL aborts any open
                        // transaction server-side and later requests cannot observe
                        // leaked uncommitted state.
                        *client_guard = None;
                    }
                    sql_res
                }
                None => Err(StorageError::DatabaseError(
                    "PostgreSQL connection invalidated after failed transaction rollback"
                        .to_string(),
                )),
            }
        };
        self.tx_gate.exit_transaction(tx_id)?;
        res?;
        tracing::debug!(tx_id, depth, "PostgreSQL transaction/savepoint rolled back");
        Ok(())
    }

    fn claim_idempotency_key(
        &self,
        key: &str,
        lease_ms: u64,
        ttl_ms: u64,
        now_ms: u64,
    ) -> Result<IdempotencyClaim, StorageError> {
        let _guard = self.tx_gate.operation_guard();
        let mut client_guard = self.lock_client()?;
        let client = client_guard.as_mut().unwrap();

        let now_i64 = now_ms.min(i64::MAX as u64) as i64;
        let lease_until_i64 = now_ms.saturating_add(lease_ms).min(i64::MAX as u64) as i64;
        let ttl_i64 = ttl_ms.min(i64::MAX as u64) as i64;

        for _ in 0..8 {
            let existing = client
                .query_opt(
                    "SELECT status, lease_until_ms, response_body, status_code, created_at_ms
                     FROM idempotency_keys WHERE key = $1",
                    &[&key],
                )
                .map_err(|e| StorageError::DatabaseError(e.to_string()))?;

            if let Some(row) = existing {
                let status: String = row.get(0);
                let lease_until: i64 = row.get(1);
                let response_body: String = row.get(2);
                let status_code: i32 = row.get(3);
                let created_at: i64 = row.get(4);

                if status == "completed" {
                    if now_ms.saturating_sub(created_at as u64) < ttl_ms {
                        return Ok(IdempotencyClaim::Cached {
                            response_body,
                            status_code: status_code as u16,
                        });
                    }
                } else if status == "pending" && now_ms < (lease_until as u64) {
                    return Ok(IdempotencyClaim::InFlight);
                }
            }

            // Database-atomic conditional claim across concurrent server instances:
            // inserts a missing key OR atomically reclaims only an expired row.
            let claimed = client
                .query_opt(
                    "WITH tok AS (
                         UPDATE idempotency_token_seq SET value = value + 1 WHERE id = 1 RETURNING value
                     )
                     INSERT INTO idempotency_keys (key, status, fencing_token, lease_until_ms, response_body, status_code, created_at_ms)
                     SELECT $1, 'pending', tok.value, $2, '', 0, $3 FROM tok
                     ON CONFLICT (key) DO UPDATE SET
                         status = 'pending',
                         fencing_token = EXCLUDED.fencing_token,
                         lease_until_ms = EXCLUDED.lease_until_ms,
                         response_body = '',
                         status_code = 0,
                         created_at_ms = EXCLUDED.created_at_ms
                     WHERE (idempotency_keys.status = 'completed'
                            AND ($4 = 0 OR ($3 >= idempotency_keys.created_at_ms AND ($3 - idempotency_keys.created_at_ms) >= $4)))
                        OR (idempotency_keys.status = 'pending' AND $3 >= idempotency_keys.lease_until_ms)
                     RETURNING fencing_token",
                    &[&key, &lease_until_i64, &now_i64, &ttl_i64],
                )
                .map_err(|e| StorageError::DatabaseError(e.to_string()))?;

            if let Some(row) = claimed {
                let token: i64 = row.get(0);
                return Ok(IdempotencyClaim::Claimed {
                    token: token as u64,
                });
            }
            // Another instance inserted/completed/reclaimed concurrently; re-read row.
        }

        Ok(IdempotencyClaim::InFlight)
    }

    fn complete_idempotency_key(
        &self,
        key: &str,
        token: FencingToken,
        response_body: &str,
        status_code: u16,
        now_ms: u64,
    ) -> Result<(), StorageError> {
        let _guard = self.tx_gate.operation_guard();
        let mut client_guard = self.lock_client()?;
        let client = client_guard.as_mut().unwrap();
        let status_i32 = status_code as i32;
        let now_i64 = now_ms as i64;
        let token_i64 = token as i64;
        let updated = client
            .execute(
                "UPDATE idempotency_keys
                 SET status = 'completed', response_body = $1, status_code = $2, created_at_ms = $3
                 WHERE key = $4 AND status = 'pending' AND fencing_token = $5",
                &[&response_body, &status_i32, &now_i64, &key, &token_i64],
            )
            .map_err(|e| StorageError::DatabaseError(e.to_string()))?;
        if updated == 0 {
            return Err(StorageError::StaleFencingToken(key.to_string()));
        }
        Ok(())
    }

    fn cleanup_expired_idempotency_keys(
        &self,
        ttl_ms: u64,
        now_ms: u64,
    ) -> Result<usize, StorageError> {
        let _guard = self.tx_gate.operation_guard();
        let mut client_guard = self.lock_client()?;
        let client = client_guard.as_mut().unwrap();
        let cutoff = now_ms.saturating_sub(ttl_ms) as i64;
        let now_i64 = now_ms as i64;
        let removed = client
            .execute(
                "DELETE FROM idempotency_keys
                 WHERE (status = 'completed' AND created_at_ms <= $1)
                    OR (status = 'pending' AND lease_until_ms <= $2)",
                &[&cutoff, &now_i64],
            )
            .map_err(|e| StorageError::DatabaseError(e.to_string()))?;
        Ok(removed as usize)
    }

    fn get_lots(
        &self,
        entity_id: &str,
        account_id: &str,
        dimension: Option<&(Arc<str>, Arc<DataValue>)>,
    ) -> Result<Vec<LotItem>, StorageError> {
        let _guard = self.tx_gate.operation_guard();
        let mut client_guard = self.lock_client()?;
        let client = client_guard.as_mut().unwrap();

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
        let _guard = self.tx_gate.operation_guard();
        let mut client_guard = self.lock_client()?;
        let client = client_guard.as_mut().unwrap();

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

        Decimal::from_str(&total_str)
            .map_err(|e| StorageError::DatabaseError(format!("Invalid decimal: {}", e)))
    }

    fn deplete_lots(
        &self,
        entity_id: &str,
        account_id: &str,
        units: Decimal,
        method: &CostMethod,
        dimensions: &BTreeMap<Arc<str>, Arc<DataValue>>,
    ) -> Result<Decimal, StorageError> {
        let _guard = self.tx_gate.operation_guard();
        let mut client_guard = self.lock_client()?;
        let client = client_guard.as_mut().unwrap();

        let order = match method {
            CostMethod::Fifo => "ASC",
            CostMethod::Lifo => "DESC",
            CostMethod::Average => "ASC",
        };

        // Build query with optional dimension filtering
        let lot_rows: Vec<(i64, String, String)> = if dimensions.is_empty() {
            let query = format!(
                "SELECT id, units_remaining, cost_per_unit FROM lots
                 WHERE entity_id = $1 AND account_id = $2 AND units_remaining::NUMERIC > 0
                 ORDER BY date {order}, id {order}"
            );
            let rows = client
                .query(&query, &[&entity_id, &account_id])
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
                 ORDER BY date {order}, id {order}",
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

        let mut parsed_lots: Vec<(i64, Decimal, Decimal)> = Vec::with_capacity(lot_rows.len());
        let mut available = Decimal::ZERO;
        for (lot_id, units_str, cpu_str) in &lot_rows {
            let lot_units = Decimal::from_str(units_str)
                .map_err(|e| StorageError::DatabaseError(format!("Invalid decimal: {}", e)))?;
            let cpu = Decimal::from_str(cpu_str)
                .map_err(|e| StorageError::DatabaseError(format!("Invalid decimal: {}", e)))?;
            available += lot_units;
            parsed_lots.push((*lot_id, lot_units, cpu));
        }

        if units > available {
            return Err(StorageError::Other(format!(
                "Insufficient units: need {}, have {}",
                units, available
            )));
        }

        if matches!(method, CostMethod::Average) {
            let total_cost: Decimal = parsed_lots
                .iter()
                .map(|(_, lot_units, cpu)| *lot_units * *cpu)
                .sum();
            let avg_cost = if available > Decimal::ZERO {
                total_cost / available
            } else {
                Decimal::ZERO
            };
            let cost_basis = (units * avg_cost).round_dp(2);

            let mut remaining = units;
            for (lot_id, lot_units, _) in &parsed_lots {
                if remaining <= Decimal::ZERO {
                    break;
                }
                if *lot_units <= remaining {
                    remaining -= *lot_units;
                    client
                        .execute(
                            "UPDATE lots SET units_remaining = '0' WHERE id = $1",
                            &[lot_id],
                        )
                        .map_err(|e| StorageError::DatabaseError(e.to_string()))?;
                } else {
                    let new_remaining = (*lot_units - remaining).to_string();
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
            // FIFO / LIFO
            let mut remaining = units;
            let mut cost_basis = Decimal::ZERO;

            for (lot_id, lot_units, cpu) in &parsed_lots {
                if remaining <= Decimal::ZERO {
                    break;
                }
                if *lot_units <= remaining {
                    remaining -= *lot_units;
                    cost_basis += *lot_units * *cpu;
                    client
                        .execute(
                            "UPDATE lots SET units_remaining = '0' WHERE id = $1",
                            &[lot_id],
                        )
                        .map_err(|e| StorageError::DatabaseError(e.to_string()))?;
                } else {
                    cost_basis += remaining * *cpu;
                    let new_remaining = (*lot_units - remaining).to_string();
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
        let _guard = self.tx_gate.operation_guard();
        let mut client_guard = self.lock_client()?;
        let client = client_guard.as_mut().unwrap();
        let ratio_str = new_per_old.to_string();

        match dimension {
            Some((dim_key, dim_val)) => {
                let dim_val_str = data_value_to_str(dim_val);
                let escaped_dim_val_str = escape_like(&dim_val_str);
                client
                    .execute(
                        "UPDATE lots SET
                            units_remaining = (units_remaining::NUMERIC * $3::NUMERIC)::TEXT,
                            cost_per_unit = (cost_per_unit::NUMERIC / $3::NUMERIC)::TEXT
                         WHERE entity_id = $1 AND account_id = $2 AND units_remaining::NUMERIC > 0
                           AND EXISTS (
                             SELECT 1 FROM lot_dimensions ld
                             WHERE ld.lot_id = lots.id AND ld.dimension_key = $4
                               AND (ld.dimension_value = $5 OR ld.dimension_value LIKE $6 || '/%' ESCAPE '\\')
                           )",
                        &[&entity_id, &account_id, &ratio_str, &dim_key.as_ref(), &dim_val_str, &escaped_dim_val_str],
                    )
                    .map_err(|e| StorageError::DatabaseError(e.to_string()))?;
            }
            None => {
                client
                    .execute(
                        "UPDATE lots SET
                            units_remaining = (units_remaining::NUMERIC * $3::NUMERIC)::TEXT,
                            cost_per_unit = (cost_per_unit::NUMERIC / $3::NUMERIC)::TEXT
                         WHERE entity_id = $1 AND account_id = $2 AND units_remaining::NUMERIC > 0",
                        &[&entity_id, &account_id, &ratio_str],
                    )
                    .map_err(|e| StorageError::DatabaseError(e.to_string()))?;
            }
        }

        Ok(())
    }

    fn get_unit_rate_id(&self, entity_id: &str, account_id: &str) -> Option<Arc<str>> {
        let _guard = self.tx_gate.operation_guard();
        let mut client_guard = self.client.lock().unwrap_or_else(|e| e.into_inner());
        let client = client_guard.as_mut()?;
        let result = client.query_opt(
            "SELECT unit_rate_id FROM accounts WHERE entity_id = $1 AND id = $2",
            &[&entity_id, &account_id],
        );
        match result {
            Ok(Some(row)) => {
                let val: Option<String> = row.get(0);
                val.map(|s| Arc::from(s.as_str()))
            }
            _ => None,
        }
    }

    fn is_unit_account(&self, entity_id: &str, account_id: &str) -> bool {
        let _guard = self.tx_gate.operation_guard();
        let mut client_guard = self.client.lock().unwrap_or_else(|e| e.into_inner());
        let Some(client) = client_guard.as_mut() else {
            return false;
        };
        let result = client.query_opt(
            "SELECT unit_rate_id IS NOT NULL FROM accounts WHERE entity_id = $1 AND id = $2",
            &[&entity_id, &account_id],
        );
        match result {
            Ok(Some(row)) => row.get::<_, bool>(0),
            _ => false,
        }
    }
}
