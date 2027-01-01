use dblentry_core::depletion::Holding;
use dblentry_core::dimensions::{decode, encode};
use dblentry_core::models::write::LotAction;
mod inventory;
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
    AccountExpression, AccountType, CostMethod, CreateRateCommand, DataValue, LedgerEntryCommand,
    LotItem, SetRateCommand, StatementTxn, StorageBackend, StorageError, TransactionId,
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

            ALTER TABLE lots ADD COLUMN IF NOT EXISTS remaining_cost TEXT;

            -- The ALTER on lots serializes migrations. Initialize only once:
            -- restarting must never rewind numbers already allocated by nextval.
            DO $$
            DECLARE
                high_water BIGINT;
            BEGIN
                IF to_regclass('dblentry_journal_seq') IS NULL THEN
                    CREATE SEQUENCE dblentry_journal_seq OWNED BY journals.sequence;
                    SELECT COALESCE(MAX(sequence), 0) INTO high_water FROM journals;
                    IF to_regclass('sequence_counter') IS NOT NULL THEN
                        SELECT GREATEST(high_water, COALESCE(MAX(value), 0))
                          INTO high_water FROM sequence_counter WHERE id=1;
                    END IF;
                    IF high_water > 0 THEN
                        PERFORM setval('dblentry_journal_seq', high_water);
                    END IF;
                END IF;
            END $$;

            -- Serialize the one-time upgrade with the preceding ALTER on lots.
            DO $$
            BEGIN
              IF to_regclass('rate_definitions') IS NULL THEN
                CREATE TABLE rate_definitions (
                    entity_id TEXT NOT NULL,
                    id TEXT NOT NULL,
                    PRIMARY KEY(entity_id, id)
                );
                INSERT INTO rate_definitions (entity_id, id)
                    SELECT DISTINCT entity_id, id FROM rates;
              END IF;
            END $$;

            CREATE TABLE IF NOT EXISTS lot_history (
                lot_id BIGINT NOT NULL REFERENCES lots(id) ON DELETE CASCADE,
                changed_on TEXT NOT NULL,
                units_remaining TEXT NOT NULL,
                cost_per_unit TEXT NOT NULL,
                remaining_cost TEXT,
                PRIMARY KEY (lot_id, changed_on)
            );

            -- The preceding ALTER on lots serializes competing upgrades.
            DO $$
            BEGIN
              IF NOT EXISTS (SELECT 1 FROM pg_attribute WHERE attrelid='accounts'::regclass
                            AND attname='last_lot_change' AND NOT attisdropped) THEN
                ALTER TABLE accounts ADD COLUMN last_lot_change TEXT;
                UPDATE accounts SET last_lot_change=history.latest
                FROM (SELECT l.entity_id, l.account_id, MAX(h.changed_on) AS latest
                      FROM lot_history h JOIN lots l ON l.id=h.lot_id
                      GROUP BY l.entity_id, l.account_id) AS history
                WHERE accounts.entity_id=history.entity_id AND accounts.id=history.account_id;
              END IF;
            END $$;

            CREATE TABLE IF NOT EXISTS lot_dimensions (
                lot_id BIGINT NOT NULL REFERENCES lots(id),
                dimension_key TEXT NOT NULL,
                dimension_value TEXT NOT NULL
            );

            CREATE INDEX IF NOT EXISTS idx_pg_lot_account ON lots(entity_id, account_id);
            ALTER TABLE journal_dimensions ADD COLUMN IF NOT EXISTS dimension_type TEXT NOT NULL DEFAULT 'string';
            ALTER TABLE ledger_entry_dimensions ADD COLUMN IF NOT EXISTS dimension_type TEXT NOT NULL DEFAULT 'string';
            ALTER TABLE lot_dimensions ADD COLUMN IF NOT EXISTS dimension_type TEXT NOT NULL DEFAULT 'string';
            CREATE INDEX IF NOT EXISTS idx_pg_lot_dims ON lot_dimensions(lot_id, dimension_key, dimension_value);
            ",
            )
            .map_err(|e| StorageError::DatabaseError(e.to_string()))?;
        Ok(())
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

impl StorageBackend for PostgresStorage {
    fn script_lock(&self) -> Option<&dblentry_core::transactions::SessionLock> {
        None
    }

    fn session_in_use_on_current_thread(&self) -> bool {
        self.pool.pinned().is_some()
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
        // Reserve names with orphaned books or rates left by older writers.
        let inserted = client
            .execute(
                "INSERT INTO entities (id) SELECT $1
                 WHERE NOT EXISTS (SELECT 1 FROM accounts WHERE entity_id = $1)
                   AND NOT EXISTS (SELECT 1 FROM rate_definitions WHERE entity_id = $1)
                   AND NOT EXISTS (SELECT 1 FROM rates WHERE entity_id = $1)
                 ON CONFLICT (id) DO NOTHING",
                &[&entity_id],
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
        self.require_entity(entity_id)?;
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

    fn create_rate(&self, entity_id: &str, rate: &CreateRateCommand) -> Result<(), StorageError> {
        self.require_entity(entity_id)?;
        let conn = self.pool.checkout()?;
        conn.borrow_mut()
            .execute(
                "INSERT INTO rate_definitions(entity_id,id) VALUES ($1,$2) ON CONFLICT DO NOTHING",
                &[&entity_id, &rate.id.as_ref()],
            )
            .map_err(|e| StorageError::DatabaseError(e.to_string()))?;
        Ok(())
    }

    fn set_rate(&self, entity_id: &str, command: &SetRateCommand) -> Result<(), StorageError> {
        self.require_entity(entity_id)?;
        let conn = self.pool.checkout()?;
        let mut client = conn.borrow_mut();
        let date_str = date_to_str(command.date);
        let val_str = command.rate.to_string();
        let changed = client
            .execute(
                "INSERT INTO rates (id, date, value, entity_id)
                 SELECT id, $2, $3, entity_id FROM rate_definitions WHERE id=$1 AND entity_id=$4
                 ON CONFLICT (entity_id, id, date) DO UPDATE SET value = $3",
                &[&command.id.as_ref(), &date_str, &val_str, &entity_id],
            )
            .map_err(|e| StorageError::DatabaseError(e.to_string()))?;
        if changed == 0 {
            return Err(StorageError::RateNotFound(command.id.to_string()));
        }
        Ok(())
    }

    fn get_rate(&self, entity_id: &str, id: &str, date: Date) -> Result<Decimal, StorageError> {
        let conn = self.pool.checkout()?;
        let mut client = conn.borrow_mut();
        let date_str = date_to_str(date);
        let result = client.query_opt(
            "SELECT (SELECT value FROM rates WHERE entity_id = $1 AND id = $2 AND date <= $3 ORDER BY date DESC LIMIT 1) FROM rate_definitions WHERE entity_id=$1 AND id=$2",
            &[&entity_id, &id, &date_str],
        );
        match result {
            Ok(Some(row)) => {
                let val = row
                    .get::<_, Option<String>>(0)
                    .ok_or(StorageError::NoRateFound)?;
                Decimal::from_str(&val)
                    .map_err(|e| StorageError::DatabaseError(format!("Invalid decimal: {}", e)))
            }
            Ok(None) => Err(StorageError::RateNotFound(id.to_string())),
            Err(e) => Err(StorageError::DatabaseError(e.to_string())),
        }
    }

    fn post_journal(&self, posting: dblentry_core::sale::Posting<'_>) -> Result<(), StorageError> {
        let (entity_id, command) = posting.details(self)?;
        command.validate_balance()?;
        // Also protect callers who continue a manual transaction after
        // a domain error (for example, a missing account on a later leg).
        let guard = TransactionGuard::begin(self)?;
        // Direct unit journals must serialize with dated sales and splits too.
        if command.ledger_entries.iter().any(|leg| {
            matches!(
                leg,
                LedgerEntryCommand::Debit { units: Some(_), .. }
                    | LedgerEntryCommand::Credit { units: Some(_), .. }
            )
        }) {
            self.prepare_script(&[entity_id])?;
            // Unit validation looks up accounts before the guarded journal insert.
            self.require_entity(entity_id)?;
        }
        command
            .validate_unit_accounts(|id| Ok(self.try_get_unit_rate_id(entity_id, id)?.is_some()))?;
        let conn = self.pool.checkout()?;
        let mut client = conn.borrow_mut();
        let jid = Uuid::new_v4().to_string();
        let date_str = date_to_str(command.date);
        let now = OffsetDateTime::now_utc().to_string();
        let amount_str = command.amount.to_string();

        let inserted = client
            .execute(
                "INSERT INTO journals (id, sequence, date, description, amount, created_at, entity_id)
                 SELECT $1, nextval('dblentry_journal_seq'), $2, $3, $4, $5, id FROM entities WHERE id = $6",
                &[
                    &jid,
                    &date_str,
                    &command.description.as_ref(),
                    &amount_str,
                    &now,
                    &entity_id,
                ],
            )
            .map_err(|e| StorageError::DatabaseError(e.to_string()))?;

        if inserted == 0 {
            return Err(StorageError::EntityNotFound(entity_id.into()));
        }

        for (k, v) in &command.dimensions {
            let (kind, dim_val) = encode(v)?;
            client
                .execute(
                    "INSERT INTO journal_dimensions (journal_id, dimension_key, dimension_value, dimension_type)
                     VALUES ($1, $2, $3, $4)",
                    &[&jid, &k.as_ref(), &dim_val, &kind],
                )
                .map_err(|e| StorageError::DatabaseError(e.to_string()))?;
        }

        for entry in &command.ledger_entries {
            let account_id = entry.account_id();
            let row = client
                .query_opt(
                    "SELECT account_type, unit_rate_id, last_lot_change FROM accounts WHERE entity_id = $1 AND id = $2",
                    &[&entity_id, &account_id.as_ref()],
                )
                .map_err(|e| StorageError::DatabaseError(e.to_string()))?
                .ok_or_else(|| StorageError::AccountNotFound(account_id.to_string()))?;

            let acct_type_str: String = row.get(0);
            let unit_rate_id: Option<String> = row.get(1);
            let last_change: Option<&str> = row.get(2);
            let acct_type = str_to_account_type(&acct_type_str);
            let signed_amount = entry.signed_amount(&acct_type);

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
                let (kind, dim_val) = encode(v)?;
                client
                    .execute(
                        "INSERT INTO ledger_entry_dimensions (ledger_entry_id, dimension_key, dimension_value, dimension_type)
                         VALUES ($1, $2, $3, $4)",
                        &[&le_id, &k.as_ref(), &dim_val, &kind],
                    )
                    .map_err(|e| StorageError::DatabaseError(e.to_string()))?;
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
                    if last_change.is_some_and(|day| day > date_str.as_str()) {
                        return Err(StorageError::Other(
                            "Cannot backdate a purchase across a later lot change".into(),
                        ));
                    }
                    let units_str = unit_count.to_string();
                    let cpu_str = cost_per_unit.to_string();
                    let lot_row = client
                        .query_one(
                            "INSERT INTO lots (account_id, date, units_remaining, cost_per_unit, journal_id, entity_id, remaining_cost)
                             VALUES ($1, $2, $3, $4, $5, $6, $7) RETURNING id",
                            &[&account_id.as_ref(), &date_str, &units_str, &cpu_str, &jid, &entity_id, &amount.to_string()],
                        )
                        .map_err(|e| StorageError::DatabaseError(e.to_string()))?;

                    let lot_id: i64 = lot_row.get(0);
                    for (k, v) in &command.dimensions {
                        let (kind, dim_val) = encode(v)?;
                        client
                            .execute(
                                "INSERT INTO lot_dimensions (lot_id, dimension_key, dimension_value, dimension_type)
                                 VALUES ($1, $2, $3, $4)",
                                &[&lot_id, &k.as_ref(), &dim_val, &kind],
                            )
                            .map_err(|e| StorageError::DatabaseError(e.to_string()))?;
                    }
                }
                Some(LotAction::Deplete {
                    units,
                    method,
                    amount,
                }) => {
                    let sale = inventory::deplete_selected(
                        &mut client,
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

        drop(client);
        guard.commit()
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
        let conn = self.pool.checkout()?;
        let mut client = conn.borrow_mut();
        let rows = client
            .query(
                "SELECT a.id, a.account_type, COALESCE(SUM(e.amount::NUMERIC),0)::TEXT
             FROM accounts a LEFT JOIN ledger_entries e
               ON e.entity_id = a.entity_id AND e.account_id = a.id
              AND e.date <= $2 AND ($3::TEXT IS NULL OR e.date >= $3)
             WHERE a.entity_id = $1 AND ($3 IS NULL OR a.account_type IN ('INCOME','EXPENSE'))
             GROUP BY a.id, a.account_type ORDER BY a.id COLLATE \"C\"",
                &[&entity_id, &date_to_str(to), &from.map(date_to_str)],
            )
            .map_err(|e| StorageError::DatabaseError(e.to_string()))?;
        rows.iter()
            .map(|row| {
                Ok(dblentry_core::TrialBalanceItem {
                    is_net_income: false,
                    account_id: row.get::<_, &str>(0).into(),
                    account_type: str_to_account_type(row.get(1)),
                    balance: decimal_value(row.get(2))?,
                })
            })
            .collect()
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
                let (kind, dim_val_str) = encode(dim_val)?;
                let escaped_dim_val_str = escape_like(&dim_val_str);
                let row = client
                    .query_one(
                        "SELECT COALESCE(SUM(le.amount::NUMERIC), 0)::TEXT
                         FROM ledger_entries le
                         JOIN ledger_entry_dimensions led ON led.ledger_entry_id = le.id
                         WHERE le.entity_id = $1 AND le.account_id = $2 AND le.date <= $3
                           AND led.dimension_key = $4 AND led.dimension_type = $7
                           AND (led.dimension_value = $5 OR led.dimension_type='string' AND led.dimension_value LIKE $6 || '/%' ESCAPE '\\')",
                        &[&entity_id, &account_id, &date_str, &dim_key.as_ref(), &dim_val_str, &escaped_dim_val_str, &kind],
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
        dblentry_core::storage::validate_statement_range(from, to)?;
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
                let (kind, dim_val_str) = encode(dim_val)?;
                let escaped_dim_val_str = escape_like(&dim_val_str);
                let row = client
                    .query_one(
                        "SELECT COALESCE(SUM(le.amount::NUMERIC), 0)::TEXT
                         FROM ledger_entries le
                         JOIN ledger_entry_dimensions led ON led.ledger_entry_id = le.id
                         WHERE le.entity_id = $1 AND le.account_id = $2 AND le.date <= $3
                           AND led.dimension_key = $4 AND led.dimension_type = $7
                           AND (led.dimension_value = $5 OR led.dimension_type='string' AND led.dimension_value LIKE $6 || '/%' ESCAPE '\\')",
                        &[&entity_id, &account_id, &balance_date_str, &dim_key.as_ref(), &dim_val_str, &escaped_dim_val_str, &kind],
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
                   AND led.dimension_key = $5 AND led.dimension_type = $8
                   AND (led.dimension_value = $6 OR led.dimension_type='string' AND led.dimension_value LIKE $7 || '/%' ESCAPE '\\')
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
                let (kind, dim_val_str) = encode(dim_val)?;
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
                            &kind,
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
        self.try_get_unit_rate_id(entity_id, account_id)?;
        let conn = self.pool.checkout()?;
        let mut client = conn.borrow_mut();
        let rows = client.query(
            "SELECT led.dimension_value, greatest(le.date, $4::text), SUM(le.amount::numeric)::text, led.dimension_type
             FROM ledger_entries le
             JOIN ledger_entry_dimensions led ON led.ledger_entry_id = le.id
             WHERE le.entity_id = $1 AND le.account_id = $2 AND led.dimension_key = $3
               AND le.date <= $5
             GROUP BY 1, 2, 4",
            &[&entity_id, &account_id, &dimension_key, &date_to_str(from), &date_to_str(to)]
        ).map_err(|e| StorageError::DatabaseError(e.to_string()))?;
        let mut movements = AccrualMovements::new();
        for row in rows {
            let value: &str = row.get(0);
            let day = str_to_date(row.get(1));
            let amount = decimal_value(row.get(2))?;
            let key = decode(row.get(3), value)?;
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
                "SELECT DISTINCT led.dimension_value,led.dimension_type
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
            result.insert(decode(row.get(1), &val)?);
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
                "SELECT id FROM rate_definitions WHERE entity_id = $1 ORDER BY id",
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

    fn is_current_transaction(&self, id: TransactionId) -> bool {
        self.pool.is_current(id)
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
        self.get_lots_at(entity_id, account_id, Date::MAX, dimension)
    }

    fn get_lots_at(
        &self,
        entity_id: &str,
        account_id: &str,
        date: Date,
        dimension: Option<&(Arc<str>, Arc<DataValue>)>,
    ) -> Result<Vec<LotItem>, StorageError> {
        if self.try_get_unit_rate_id(entity_id, account_id)?.is_none() {
            return Err(StorageError::Other(format!(
                "Account @{account_id} is not a unit account"
            )));
        }
        let conn = self.pool.checkout()?;
        let mut client = conn.borrow_mut();

        inventory::read_lots(&mut client, entity_id, account_id, date, dimension)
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
        if self.try_get_unit_rate_id(entity_id, account_id)?.is_none() {
            return Err(StorageError::Other(format!(
                "Account @{account_id} is not a unit account"
            )));
        }
        let conn = self.pool.checkout()?;
        let mut client = conn.borrow_mut();

        inventory::read_units(&mut client, entity_id, account_id, date, dimension)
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
        if self.pool.pinned().is_none() {
            return self.standalone(|| {
                self.deplete_with_allocations(
                    entity_id, account_id, date, units, method, dimensions,
                )
            });
        }
        // Take the entity lock in a separate statement. At READ COMMITTED
        // a blocked lot query can otherwise see a newer row with stale history.
        self.prepare_script(&[entity_id])?;
        self.require_entity(entity_id)?;
        let conn = self.pool.checkout()?;
        let mut client = conn.borrow_mut();

        inventory::deplete_selected(
            &mut client,
            entity_id,
            account_id,
            date,
            units,
            method,
            dimensions,
        )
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
        self.standalone(|| {
            self.prepare_script(&[entity_id])?;
            self.require_entity(entity_id)?;
            if self.try_get_unit_rate_id(entity_id, account_id)?.is_none() {
                return Err(StorageError::Other(format!(
                    "Account @{account_id} is not a unit account"
                )));
            }
            let conn = self.pool.checkout()?;
            let mut client = conn.borrow_mut();
            let lots =
                inventory::selected_lots(&mut client, entity_id, account_id, date, &filters)?;
            let mut ids = Vec::new();
            let mut units = Vec::new();
            let mut prices = Vec::new();
            let mut costs = Vec::new();
            for (id, holding, price) in lots {
                // Materialize legacy basis before rounding the new unit price.
                costs.push(holding.total(price)?.to_string());
                ids.push(id);
                units.push(ratio.units(holding.units)?.to_string());
                prices.push(ratio.price(price)?.to_string());
            }
            inventory::remember(&mut client, entity_id, account_id, &ids, date)?;
            client
                .execute(
                    "UPDATE lots SET units_remaining = v.units, cost_per_unit = v.price, remaining_cost = v.cost
                 FROM unnest($1::bigint[], $2::text[], $3::text[], $4::text[]) AS v(id, units, price, cost)
                 WHERE lots.id = v.id",
                    &[&ids, &units, &prices, &costs],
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
            .ok_or_else(|| StorageError::AccountNotFound(account_id.into()))?
            .get::<_, Option<String>>(0)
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
