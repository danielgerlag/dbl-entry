use dblentry_core::decimal::SplitRatio;
use dblentry_core::decimal::{add_amount, ExactSum};
use dblentry_core::depletion::{Holding, Sale};
use dblentry_core::models::write::LotAction;
use dblentry_core::transactions::SessionLock;
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    ops::Bound,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, RwLock,
    },
};

use rust_decimal::Decimal;
use time::Date;
use uuid::Uuid;

use dblentry_core::storage::AccrualMovements;
use dblentry_core::storage::{StorageBackend, StorageError, TransactionId};
use dblentry_core::{
    AccountExpression, AccountType, CostMethod, CreateRateCommand, DataValue, JournalEntry,
    LotItem, SetRateCommand, StatementTxn,
};

const DEFAULT_ENTITY: &str = "default";

#[derive(Clone)]
struct EntityData {
    ledger_accounts: BTreeMap<Arc<str>, LedgerStore>,
    rates: BTreeMap<Arc<str>, RateStore>,
    journals: BTreeMap<u128, JournalEntry>,
    lot_stores: BTreeMap<Arc<str>, LotStoreData>,
    unit_rate_links: BTreeMap<Arc<str>, Arc<str>>,
}

impl EntityData {
    fn new() -> Self {
        Self {
            ledger_accounts: BTreeMap::new(),
            rates: BTreeMap::new(),
            journals: BTreeMap::new(),
            lot_stores: BTreeMap::new(),
            unit_rate_links: BTreeMap::new(),
        }
    }
}

struct Snapshot {
    entities: BTreeMap<Arc<str>, EntityData>,
    sequence_value: u64,
}

pub struct InMemoryStorage {
    session: SessionLock,
    entities: RwLock<BTreeMap<Arc<str>, EntityData>>,
    sequence_counter: AtomicU64,
    tx_counter: AtomicU64,
    snapshots: RwLock<HashMap<TransactionId, Snapshot>>,
}

impl Default for InMemoryStorage {
    fn default() -> Self {
        Self::new()
    }
}

impl InMemoryStorage {
    pub fn new() -> Self {
        let mut entities = BTreeMap::new();
        entities.insert(Arc::from(DEFAULT_ENTITY), EntityData::new());
        Self {
            session: SessionLock::default(),
            entities: RwLock::new(entities),
            sequence_counter: AtomicU64::new(1),
            tx_counter: AtomicU64::new(1),
            snapshots: RwLock::new(HashMap::new()),
        }
    }

    fn next_sequence(&self) -> u64 {
        self.sequence_counter.fetch_add(1, Ordering::SeqCst)
    }
}

impl StorageBackend for InMemoryStorage {
    fn session_lock(&self) -> &SessionLock {
        &self.session
    }

    fn atomic_write_lock(&self) -> Option<&SessionLock> {
        Some(&self.session)
    }

    fn create_entity(&self, entity_id: &str) -> Result<(), StorageError> {
        let _session = self.session.lock();
        let mut entities = self.entities.write().unwrap();
        let key: Arc<str> = Arc::from(entity_id);
        if entities.contains_key(&key) {
            return Err(StorageError::EntityAlreadyExists(entity_id.to_string()));
        }
        entities.insert(key, EntityData::new());
        Ok(())
    }

    fn list_entities(&self) -> Vec<Arc<str>> {
        let _session = self.session.lock();
        self.entities.read().unwrap().keys().cloned().collect()
    }

    fn entity_exists(&self, entity_id: &str) -> bool {
        let _session = self.session.lock();
        self.entities.read().unwrap().contains_key(entity_id)
    }

    fn create_account(
        &self,
        entity_id: &str,
        account: &AccountExpression,
    ) -> Result<(), StorageError> {
        let _session = self.session.lock();
        let mut entities = self.entities.write().unwrap();
        let entity = entities
            .get_mut(entity_id)
            .ok_or_else(|| StorageError::EntityNotFound(entity_id.to_string()))?;
        if entity.ledger_accounts.contains_key(&account.id) {
            return Err(StorageError::DuplicateAccount(account.id.to_string()));
        }
        entity.ledger_accounts.insert(
            account.id.clone(),
            LedgerStore::new(account.account_type.clone()),
        );
        if let Some(ref rate_id) = account.unit_rate_id {
            entity
                .lot_stores
                .insert(account.id.clone(), LotStoreData::new());
            entity
                .unit_rate_links
                .insert(account.id.clone(), rate_id.clone());
        }
        Ok(())
    }

    fn create_rate(&self, entity_id: &str, rate: &CreateRateCommand) -> Result<(), StorageError> {
        let _session = self.session.lock();
        let mut entities = self.entities.write().unwrap();
        let entity = entities
            .get_mut(entity_id)
            .ok_or_else(|| StorageError::EntityNotFound(entity_id.to_string()))?;
        entity
            .rates
            .entry(rate.id.clone())
            .or_insert_with(RateStore::new);
        Ok(())
    }

    fn set_rate(&self, entity_id: &str, command: &SetRateCommand) -> Result<(), StorageError> {
        let _session = self.session.lock();
        let mut entities = self.entities.write().unwrap();
        let entity = entities
            .get_mut(entity_id)
            .ok_or_else(|| StorageError::EntityNotFound(entity_id.to_string()))?;
        let rate_store = entity
            .rates
            .get_mut(&command.id)
            .ok_or_else(|| StorageError::RateNotFound(command.id.to_string()))?;
        rate_store.add_rate(command.date, command.rate);
        Ok(())
    }

    fn get_rate(&self, entity_id: &str, id: &str, date: Date) -> Result<Decimal, StorageError> {
        let _session = self.session.lock();
        let entities = self.entities.read().unwrap();
        let entity = entities
            .get(entity_id)
            .ok_or_else(|| StorageError::EntityNotFound(entity_id.to_string()))?;
        let rate_store = entity
            .rates
            .get(id)
            .ok_or_else(|| StorageError::RateNotFound(id.to_string()))?;
        rate_store.get_rate(date)
    }

    fn post_journal(&self, posting: dblentry_core::sale::Posting<'_>) -> Result<(), StorageError> {
        let (entity_id, command) = posting.details(self)?;
        for value in command.dimensions.values() {
            dblentry_core::dimensions::encode(value)?;
        }
        let _session = self.session.lock();
        command.validate_balance()?;
        let jid = Uuid::new_v4().as_u128();
        let mut entities = self.entities.write().unwrap();
        let entity = entities
            .get_mut(entity_id)
            .ok_or_else(|| StorageError::EntityNotFound(entity_id.to_string()))?;

        command.validate_unit_accounts(|id| {
            if !entity.ledger_accounts.contains_key(id) {
                return Err(StorageError::AccountNotFound(id.into()));
            }
            Ok(entity.lot_stores.contains_key(id))
        })?;

        // Each leg sees the staged effects of earlier legs in this journal.
        let mut staged: BTreeMap<Arc<str>, LotEdits> = BTreeMap::new();
        for leg in &command.ledger_entries {
            let account_id = leg.account_id();
            if !entity.ledger_accounts.contains_key(account_id) {
                return Err(StorageError::AccountNotFound(account_id.to_string()));
            }
            if let Some(lots) = entity.lot_stores.get(account_id) {
                let Some(action) = posting.lot_action(leg)? else {
                    continue;
                };
                let edits = staged.entry(account_id.clone()).or_default();
                match action {
                    LotAction::Purchase { units, price, cost } => {
                        if lots.last_change.is_some_and(|day| day > command.date) {
                            return Err(StorageError::Other(
                                "Cannot backdate a purchase across a later lot change".into(),
                            ));
                        }
                        edits.purchases.push(LotItem {
                            date: command.date,
                            units,
                            cost_per_unit: price,
                            total_cost: cost,
                            dimensions: command.dimensions.clone(),
                        });
                    }
                    LotAction::Deplete {
                        units,
                        method,
                        amount,
                    } => {
                        let sale = edits.deplete(
                            lots,
                            Some(command.date),
                            units,
                            &method,
                            &command.dimensions,
                        )?;
                        sale.validate_credit(amount, &command.dimensions)?;
                    }
                }
            }
        }
        for (account, edits) in staged {
            edits.apply(
                entity
                    .lot_stores
                    .get_mut(&account)
                    .expect("validated lot store"),
                Some(command.date),
            );
        }
        let seq = self.next_sequence();

        let entry = JournalEntry {
            id: jid,
            sequence: seq,
            date: command.date,
            description: command.description.clone(),
            amount: command.amount,
            dimensions: command.dimensions.clone(),
            created_at: time::OffsetDateTime::now_utc(),
        };

        entity.journals.insert(jid, entry);
        for leg in &command.ledger_entries {
            let account = entity
                .ledger_accounts
                .get_mut(leg.account_id())
                .expect("validated above");
            account.add_entry(
                command.date,
                jid,
                leg.signed_amount(&account.account_type),
                &command.dimensions,
            );
        }
        Ok(())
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
        let entities = self.entities.read().unwrap();
        let Some(entity) = entities.get(entity_id) else {
            return Ok(vec![]);
        };
        let mut items = Vec::new();
        for (id, account) in &entity.ledger_accounts {
            if from.is_some()
                && !matches!(
                    account.account_type,
                    AccountType::Income | AccountType::Expense
                )
            {
                continue;
            }
            let mut total = ExactSum::default();
            for (_, day) in account.days.range((
                from.map_or(Bound::Unbounded, Bound::Included),
                Bound::Included(to),
            )) {
                total.merge(&day.total);
            }
            items.push(dblentry_core::TrialBalanceItem {
                is_net_income: false,
                account_id: id.clone(),
                account_type: account.account_type.clone(),
                balance: total.finish()?,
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
        if let Some((_, value)) = dimension {
            dblentry_core::dimensions::encode(value)?;
        }
        let _session = self.session.lock();
        let entities = self.entities.read().unwrap();
        let entity = entities
            .get(entity_id)
            .ok_or_else(|| StorageError::EntityNotFound(entity_id.to_string()))?;
        let acct = entity
            .ledger_accounts
            .get(account_id)
            .ok_or_else(|| StorageError::AccountNotFound(account_id.to_string()))?;
        acct.get_balance(date, dimension)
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
        if let Some((_, value)) = dimension {
            dblentry_core::dimensions::encode(value)?;
        }
        let _session = self.session.lock();
        let entities = self.entities.read().unwrap();
        let entity = entities
            .get(entity_id)
            .ok_or_else(|| StorageError::EntityNotFound(entity_id.to_string()))?;
        let acct = entity
            .ledger_accounts
            .get(account_id)
            .ok_or_else(|| StorageError::AccountNotFound(account_id.to_string()))?;
        let entries = acct.get_statement(from, to, dimension)?;

        let mut result = Vec::new();
        for e in entries {
            if let Some(j) = entity.journals.get(&e.0) {
                result.push(StatementTxn {
                    journal_id: e.0,
                    date: j.date,
                    description: j.description.clone(),
                    amount: e.1,
                    balance: e.2,
                });
            }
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
        let entities = self.entities.read().unwrap();
        let entity = entities
            .get(entity_id)
            .ok_or_else(|| StorageError::EntityNotFound(entity_id.to_string()))?;
        let account = entity
            .ledger_accounts
            .get(account_id)
            .ok_or_else(|| StorageError::AccountNotFound(account_id.to_string()))?;
        let mut movements: BTreeMap<Date, HashMap<_, ExactSum>> = BTreeMap::new();
        for (&date, day) in account.days.range(..=to) {
            if let Some(values) = day.sum_by_dimension.get(dimension_key) {
                let changes = movements.entry(date.max(from)).or_default();
                for (key, amount) in values {
                    changes.entry(key.clone()).or_default().merge(amount);
                }
            }
        }
        movements
            .into_iter()
            .map(|(date, values)| {
                let changes = values
                    .into_iter()
                    .map(|(key, sum)| Ok((key, sum.finish()?)))
                    .collect::<Result<_, StorageError>>()?;
                Ok((date, changes))
            })
            .collect()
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
        let entities = self.entities.read().unwrap();
        let entity = entities
            .get(entity_id)
            .ok_or_else(|| StorageError::EntityNotFound(entity_id.to_string()))?;
        let acct = entity
            .ledger_accounts
            .get(account_id)
            .ok_or_else(|| StorageError::AccountNotFound(account_id.to_string()))?;
        Ok(acct.get_dimension_values(dimension_key, from, to))
    }

    fn list_accounts(&self, entity_id: &str) -> Vec<(Arc<str>, AccountType)> {
        let _session = self.session.lock();
        let entities = self.entities.read().unwrap();
        match entities.get(entity_id) {
            Some(entity) => entity
                .ledger_accounts
                .iter()
                .map(|(k, v)| (k.clone(), v.account_type.clone()))
                .collect(),
            None => Vec::new(),
        }
    }

    fn list_rates(&self, entity_id: &str) -> Vec<Arc<str>> {
        let _session = self.session.lock();
        let entities = self.entities.read().unwrap();
        match entities.get(entity_id) {
            Some(entity) => entity.rates.keys().cloned().collect(),
            None => Vec::new(),
        }
    }

    fn is_current_transaction(&self, id: TransactionId) -> bool {
        let _session = self.session.lock();
        self.snapshots.read().unwrap().contains_key(&id)
    }

    fn begin_transaction(&self) -> Result<TransactionId, StorageError> {
        let _session = self.session.lock();
        let tx_id = self.tx_counter.fetch_add(1, Ordering::SeqCst);
        let snapshot = Snapshot {
            entities: self.entities.read().unwrap().clone(),
            sequence_value: self.sequence_counter.load(Ordering::SeqCst),
        };
        self.snapshots.write().unwrap().insert(tx_id, snapshot);
        tracing::debug!(tx_id, "Transaction started");
        Ok(tx_id)
    }

    fn commit_transaction(&self, tx_id: TransactionId) -> Result<(), StorageError> {
        let _session = self.session.lock();
        self.snapshots
            .write()
            .unwrap()
            .remove(&tx_id)
            .ok_or(StorageError::NoActiveTransaction)?;
        tracing::debug!(tx_id, "Transaction committed");
        Ok(())
    }

    fn rollback_transaction(&self, tx_id: TransactionId) -> Result<(), StorageError> {
        let _session = self.session.lock();
        let snapshot = self
            .snapshots
            .write()
            .unwrap()
            .remove(&tx_id)
            .ok_or(StorageError::NoActiveTransaction)?;
        *self.entities.write().unwrap() = snapshot.entities;
        self.sequence_counter
            .store(snapshot.sequence_value, Ordering::SeqCst);
        tracing::debug!(tx_id, "Transaction rolled back");
        Ok(())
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
        if let Some((_, value)) = dimension {
            dblentry_core::dimensions::encode(value)?;
        }
        let _session = self.session.lock();
        let entities = self.entities.read().unwrap();
        let entity = entities
            .get(entity_id)
            .ok_or_else(|| StorageError::EntityNotFound(entity_id.to_string()))?;
        if !entity.ledger_accounts.contains_key(account_id) {
            return Err(StorageError::AccountNotFound(account_id.into()));
        }
        match entity.lot_stores.get(account_id) {
            Some(store) => Ok(store.open_lots_filtered(date, dimension)),
            None => Err(StorageError::Other(format!(
                "Account @{} is not a unit account",
                account_id
            ))),
        }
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
        if let Some((_, value)) = dimension {
            dblentry_core::dimensions::encode(value)?;
        }
        let _session = self.session.lock();
        let entities = self.entities.read().unwrap();
        let entity = entities
            .get(entity_id)
            .ok_or_else(|| StorageError::EntityNotFound(entity_id.to_string()))?;
        if !entity.ledger_accounts.contains_key(account_id) {
            return Err(StorageError::AccountNotFound(account_id.into()));
        }
        match entity.lot_stores.get(account_id) {
            Some(store) => store.total_units_filtered(date, dimension),
            None => Err(StorageError::Other(format!(
                "Account @{} is not a unit account",
                account_id
            ))),
        }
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
        for value in dimensions.values() {
            dblentry_core::dimensions::encode(value)?;
        }
        let _session = self.session.lock();
        let mut entities = self.entities.write().unwrap();
        let entity = entities
            .get_mut(entity_id)
            .ok_or_else(|| StorageError::EntityNotFound(entity_id.to_string()))?;
        let store = entity.lot_stores.get_mut(account_id).ok_or_else(|| {
            StorageError::Other(format!("Account @{} is not a unit account", account_id))
        })?;
        let mut edits = LotEdits::default();
        let cost = edits.deplete(store, date, units, method, dimensions)?;
        edits.apply(store, date);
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
        if let Some((_, value)) = dimension {
            dblentry_core::dimensions::encode(value)?;
        }
        let _session = self.session.lock();
        let mut entities = self.entities.write().unwrap();
        let entity = entities
            .get_mut(entity_id)
            .ok_or_else(|| StorageError::EntityNotFound(entity_id.to_string()))?;
        if !entity.ledger_accounts.contains_key(account_id) {
            return Err(StorageError::AccountNotFound(account_id.into()));
        }
        let store = entity.lot_stores.get_mut(account_id).ok_or_else(|| {
            StorageError::Other(format!("Account @{} is not a unit account", account_id))
        })?;
        store.split_filtered(date, ratio, dimension)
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
        let entities = self.entities.read().unwrap();
        let entity = entities
            .get(entity_id)
            .ok_or_else(|| StorageError::EntityNotFound(entity_id.into()))?;
        if !entity.ledger_accounts.contains_key(account_id) {
            return Err(StorageError::AccountNotFound(account_id.into()));
        }
        Ok(entity.unit_rate_links.get(account_id).cloned())
    }

    fn is_unit_account(&self, entity_id: &str, account_id: &str) -> bool {
        let _session = self.session.lock();
        let entities = self.entities.read().unwrap();
        entities
            .get(entity_id)
            .map(|e| e.lot_stores.contains_key(account_id))
            .unwrap_or(false)
    }
}

#[derive(Clone)]
struct LedgerStore {
    account_type: AccountType,
    days: BTreeMap<Date, LedgerDay>,
}

impl LedgerStore {
    pub fn new(account_type: AccountType) -> Self {
        Self {
            account_type,
            days: BTreeMap::new(),
        }
    }

    pub fn add_entry(
        &mut self,
        date: Date,
        journal_id: u128,
        amount: Decimal,
        dimensions: &BTreeMap<Arc<str>, Arc<DataValue>>,
    ) {
        let day = self.days.entry(date).or_insert(LedgerDay::new());
        day.add_entry(journal_id, amount, dimensions);
    }

    pub fn get_balance(
        &self,
        date: Date,
        dimension: Option<&(Arc<str>, Arc<DataValue>)>,
    ) -> Result<Decimal, StorageError> {
        let mut balance = ExactSum::default();
        for day in self.days.range(..=date).map(|(_, day)| day) {
            if let Some(key) = dimension {
                if let Some(direct) = day
                    .sum_by_dimension
                    .get(&key.0)
                    .and_then(|values| values.get(&key.1))
                {
                    balance.merge(direct);
                }
                if let Some(children) = day.descendants.get(key) {
                    balance.merge(children);
                }
            } else {
                balance.merge(&day.total);
            }
        }
        balance.finish()
    }

    pub fn get_statement(
        &self,
        from: Bound<Date>,
        to: Bound<Date>,
        dimension: Option<&(Arc<str>, Arc<DataValue>)>,
    ) -> Result<Vec<(u128, Decimal, Decimal)>, StorageError> {
        let mut result = Vec::new();

        let balance_date = match from {
            Bound::Included(d) => d.previous_day().unwrap_or(d),
            Bound::Excluded(d) => d,
            Bound::Unbounded => Date::MIN,
        };

        let mut balance = self.get_balance(balance_date, dimension)?;

        let days = self.days.range((from, to));
        for (_, day) in days {
            let entries = day.get_entries(dimension);
            for (jid, amt) in entries {
                balance = add_amount(balance, amt)?;
                result.push((jid, amt, balance));
            }
        }

        Ok(result)
    }

    pub fn get_dimension_values(
        &self,
        dimension_key: Arc<str>,
        from: Date,
        to: Date,
    ) -> HashSet<Arc<DataValue>> {
        let mut result = HashSet::new();
        let days = self
            .days
            .range((Bound::Included(from), Bound::Included(to)));
        for (_, day) in days {
            let values = day.get_dimension_values(dimension_key.clone());
            result.extend(values);
        }
        result
    }
}

#[derive(Debug, Clone)]
struct LedgerDay {
    descendants: HashMap<(Arc<str>, Arc<DataValue>), ExactSum>,
    sum_by_dimension: HashMap<Arc<str>, HashMap<Arc<DataValue>, ExactSum>>,
    total: ExactSum,
    // Multiple legs of one journal can post to this account. Preserve posting order.
    entries: Vec<(u128, Decimal)>,
    entry_by_dimension: HashMap<(Arc<str>, Arc<DataValue>), Vec<usize>>,
}

impl LedgerDay {
    pub fn new() -> Self {
        Self {
            descendants: HashMap::new(),
            sum_by_dimension: HashMap::new(),
            total: ExactSum::default(),
            entries: Vec::new(),
            entry_by_dimension: HashMap::new(),
        }
    }

    pub fn add_entry(
        &mut self,
        journal_id: u128,
        amount: Decimal,
        dimensions: &BTreeMap<Arc<str>, Arc<DataValue>>,
    ) {
        let index = self.entries.len();
        self.entries.push((journal_id, amount));
        for (k, v) in dimensions {
            let e = self
                .entry_by_dimension
                .entry((k.clone(), v.clone()))
                .or_default();
            e.push(index);
            // Also index at ancestor prefixes for hierarchical matching
            if let DataValue::String(s) = v.as_ref() {
                for prefix in ancestor_prefixes(s) {
                    let ancestor_val: Arc<DataValue> =
                        Arc::new(DataValue::String(Arc::from(prefix.as_str())));
                    let e = self
                        .entry_by_dimension
                        .entry((k.clone(), ancestor_val))
                        .or_default();
                    e.push(index);
                }
            }
        }

        self.increment_balance(dimensions, amount);
    }

    fn increment_balance(
        &mut self,
        dimensions: &BTreeMap<Arc<str>, Arc<DataValue>>,
        amount: Decimal,
    ) {
        self.total.push(amount);
        for (dimension, value) in dimensions {
            let dim_map = self.sum_by_dimension.entry(dimension.clone()).or_default();

            // Store at exact value
            dim_map.entry(value.clone()).or_default().push(amount);

            // Also store at each ancestor prefix for hierarchical queries
            if let DataValue::String(s) = value.as_ref() {
                for prefix in ancestor_prefixes(s) {
                    let ancestor_val: Arc<DataValue> =
                        Arc::new(DataValue::String(Arc::from(prefix.as_str())));
                    self.descendants
                        .entry((dimension.clone(), ancestor_val))
                        .or_default()
                        .push(amount);
                }
            }
        }
    }

    pub fn get_dimension_values(&self, dimension: Arc<str>) -> HashSet<Arc<DataValue>> {
        match self.sum_by_dimension.get(&dimension) {
            Some(d) => d.keys().cloned().collect(),
            None => HashSet::new(),
        }
    }

    pub fn get_entries(
        &self,
        dimension: Option<&(Arc<str>, Arc<DataValue>)>,
    ) -> Vec<(u128, Decimal)> {
        match dimension {
            Some(key) => self
                .entry_by_dimension
                .get(key)
                .into_iter()
                .flatten()
                .map(|&index| self.entries[index])
                .collect(),
            None => self.entries.clone(),
        }
    }
}

#[derive(Clone)]
struct RateStore {
    values: BTreeMap<Date, Decimal>,
}

impl RateStore {
    pub fn new() -> Self {
        Self {
            values: BTreeMap::new(),
        }
    }

    pub fn add_rate(&mut self, date: Date, value: Decimal) {
        self.values.insert(date, value);
    }

    pub fn get_rate(&self, date: Date) -> Result<Decimal, StorageError> {
        let mut rates = self.values.range((Bound::Unbounded, Bound::Included(date)));
        match rates.next_back() {
            Some((_, rate)) => Ok(*rate),
            None => Err(StorageError::NoRateFound),
        }
    }
}

/// Returns all proper ancestor prefixes of a `/`-separated path.
/// e.g., "Americas/US/West" → ["Americas", "Americas/US"]
fn ancestor_prefixes(path: &str) -> Vec<String> {
    let mut prefixes = Vec::new();
    let mut pos = 0;
    for (i, c) in path.char_indices() {
        if c == '/' {
            prefixes.push(path[..i].to_string());
            pos = i + 1;
        }
    }
    let _ = pos; // suppress unused
    prefixes
}

/// Check if a lot matches a dimension filter with hierarchical prefix matching.
/// A dimension value "Americas/US" matches "Americas", "Americas/US", but not "Americas/EU".
fn dimension_matches(
    lot_dims: &BTreeMap<Arc<str>, Arc<DataValue>>,
    filter: &(Arc<str>, Arc<DataValue>),
) -> bool {
    let (key, filter_val) = filter;
    match lot_dims.get(key.as_ref()) {
        Some(lot_val) => {
            if lot_val == filter_val {
                return true;
            }
            // Hierarchical prefix match: filter "Americas" matches lot "Americas/US/West"
            if let (DataValue::String(filter_s), DataValue::String(lot_s)) =
                (filter_val.as_ref(), lot_val.as_ref())
            {
                let prefix = filter_s.as_ref();
                let value = lot_s.as_ref();
                value.starts_with(prefix) && value.as_bytes().get(prefix.len()) == Some(&b'/')
            } else {
                false
            }
        }
        None => false,
    }
}

/// Check if a lot matches a full set of dimensions for exact pool matching.
/// Empty dimensions map matches all lots (backward compatible).
fn dimensions_match_exact(
    lot_dims: &BTreeMap<Arc<str>, Arc<DataValue>>,
    filter_dims: &BTreeMap<Arc<str>, Arc<DataValue>>,
) -> bool {
    if filter_dims.is_empty() {
        return true;
    }
    for (key, val) in filter_dims {
        match lot_dims.get(key.as_ref()) {
            Some(lot_val) => {
                if lot_val != val {
                    // Also try hierarchical prefix match
                    if let (DataValue::String(filter_s), DataValue::String(lot_s)) =
                        (val.as_ref(), lot_val.as_ref())
                    {
                        let prefix = filter_s.as_ref();
                        let value = lot_s.as_ref();
                        if !(value == prefix
                            || (value.starts_with(prefix)
                                && value.as_bytes().get(prefix.len()) == Some(&b'/')))
                        {
                            return false;
                        }
                    } else {
                        return false;
                    }
                }
            }
            None => return false,
        }
    }
    true
}

/// Only retain purchases and affected quantities. A purchase alone never
/// has to walk or copy the existing holding.
#[derive(Default)]
struct LotEdits {
    purchases: Vec<LotItem>,
    remaining: BTreeMap<usize, Holding>,
}

impl LotEdits {
    fn deplete(
        &mut self,
        store: &LotStoreData,
        date: Option<Date>,
        units: Decimal,
        method: &CostMethod,
        dimensions: &BTreeMap<Arc<str>, Arc<DataValue>>,
    ) -> Result<Sale, StorageError> {
        let mut lots = Vec::new();
        for (id, lot) in store.lots.iter().chain(&self.purchases).enumerate() {
            if date.is_some_and(|d| lot.date > d)
                || !dimensions_match_exact(&lot.dimensions, dimensions)
            {
                continue;
            }
            store.check_date(id, date)?;
            let holding = self.remaining.get(&id).copied().unwrap_or(Holding {
                units: lot.units,
                cost: Some(lot.total_cost),
            });
            if holding.units > Decimal::ZERO {
                lots.push((lot.date, (id, holding, lot.cost_per_unit)));
            }
        }
        lots.sort_by_key(|l| l.0);
        let sale = dblentry_core::depletion::plan(
            lots.into_iter().map(|(_, lot)| lot).collect(),
            units,
            method,
        )?;
        let result = sale.allocations(|&id| {
            let lot = store
                .lots
                .get(id)
                .unwrap_or_else(|| &self.purchases[id - store.lots.len()]);
            Ok(lot.dimensions.clone())
        })?;
        self.remaining.extend(
            sale.changes
                .into_iter()
                .map(|change| (change.id, change.remaining)),
        );
        Ok(result)
    }

    fn apply(self, store: &mut LotStoreData, date: Option<Date>) {
        store.lots.extend(self.purchases);
        for (id, remaining) in self.remaining {
            store.remember(id, date);
            store.lots[id].units = remaining.units;
            store.lots[id].total_cost = remaining.cost.expect("memory lots have carrying amounts");
        }
    }
}

#[derive(Clone)]
struct LotStoreData {
    lots: Vec<LotItem>,
    // State just before the first change to a lot on each effective date.
    history: BTreeMap<(usize, Date), LotItem>,
    last_change: Option<Date>,
}

impl LotStoreData {
    fn new() -> Self {
        Self {
            lots: Vec::new(),
            history: BTreeMap::new(),
            last_change: None,
        }
    }

    fn remember(&mut self, id: usize, date: Option<Date>) {
        if let Some(day) = date {
            self.last_change = self.last_change.max(Some(day));
            self.history
                .entry((id, day))
                .or_insert_with(|| self.lots[id].clone());
        }
    }

    fn next_change(&self, id: usize, day: Date) -> Option<&LotItem> {
        self.history
            .range((Bound::Excluded((id, day)), Bound::Included((id, Date::MAX))))
            .next()
            .map(|(_, lot)| lot)
    }

    fn check_date(&self, id: usize, date: Option<Date>) -> Result<(), StorageError> {
        if date.is_some_and(|day| self.next_change(id, day).is_some()) {
            return Err(StorageError::Other(
                "Cannot backdate inventory across a later lot change".into(),
            ));
        }
        Ok(())
    }

    fn at(&self, date: Date) -> impl Iterator<Item = &LotItem> {
        self.lots
            .iter()
            .enumerate()
            .filter(move |(_, lot)| lot.date <= date)
            .map(move |(id, lot)| self.next_change(id, date).unwrap_or(lot))
            .filter(|lot| lot.units > Decimal::ZERO)
    }

    fn total_units_filtered(
        &self,
        date: Date,
        dimension: Option<&(Arc<str>, Arc<DataValue>)>,
    ) -> Result<Decimal, StorageError> {
        let mut sum = ExactSum::default();
        for lot in self.at(date) {
            if dimension.is_none_or(|filter| dimension_matches(&lot.dimensions, filter)) {
                sum.push(lot.units);
            }
        }
        sum.finish()
    }

    fn open_lots_filtered(
        &self,
        date: Date,
        dimension: Option<&(Arc<str>, Arc<DataValue>)>,
    ) -> Vec<LotItem> {
        let mut lots: Vec<_> = self
            .at(date)
            .filter(|lot| dimension.is_none_or(|filter| dimension_matches(&lot.dimensions, filter)))
            .cloned()
            .collect();
        lots.sort_by_key(|lot| lot.date);
        lots
    }

    fn split_filtered(
        &mut self,
        date: Option<Date>,
        ratio: SplitRatio,
        dimension: Option<&(Arc<str>, Arc<DataValue>)>,
    ) -> Result<(), StorageError> {
        // Validate all results before mutating any lot, even outside a script.
        let mut changes = Vec::new();
        for (id, lot) in self.lots.iter().enumerate() {
            if date.is_some_and(|d| lot.date > d)
                || dimension.is_some_and(|filter| !dimension_matches(&lot.dimensions, filter))
            {
                continue;
            }
            self.check_date(id, date)?;
            if lot.units > Decimal::ZERO {
                let units = ratio.units(lot.units)?;
                let price = ratio.price(lot.cost_per_unit)?;
                changes.push((id, units, price));
            }
        }
        for (id, units, price) in changes {
            self.remember(id, date);
            let lot = &mut self.lots[id];
            lot.units = units;
            lot.cost_per_unit = price;
        }
        Ok(())
    }
}
