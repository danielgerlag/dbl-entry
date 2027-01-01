use dblentry_core::decimal::{add_amount, multiply_amount};
use std::{collections::BTreeMap, fmt::Display, sync::Arc};

use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use time::Date;

use crate::{
    ast::{
        self, AccountExpression, AccrueCommand, Compounding, CreateCommand, CreateRateExpression,
        DistributeCommand, GetExpression, JournalExpression, LedgerOperation, Period, SellCommand,
        SetCommand, SetRateExpression, SplitCommand, Statement,
    },
    evaluator::{
        EvaluationError, ExpressionEvaluationContext, ExpressionEvaluator, QueryVariables,
    },
    models::{
        write::{CreateJournalCommand, CreateRateCommand, LedgerEntryCommand, SetRateCommand},
        DataValue,
    },
    storage::{StorageBackend, TransactionId, DEFAULT_ENTITY},
};

#[derive(Debug, Clone, PartialEq)]
pub struct ExecutionContext {
    pub effective_date: Date,
    pub variables: QueryVariables,
    pub transaction_id: Option<TransactionId>,
    pub entity_id: Arc<str>,
}

impl ExecutionContext {
    pub fn new(effective_date: Date, variables: QueryVariables) -> Self {
        Self {
            effective_date,
            variables,
            transaction_id: None,
            entity_id: Arc::from(DEFAULT_ENTITY),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct ExecutionResult {
    pub variables: QueryVariables,
    pub journals_created: usize,
}

impl Default for ExecutionResult {
    fn default() -> Self {
        Self::new()
    }
}

impl ExecutionResult {
    pub fn new() -> Self {
        Self {
            variables: QueryVariables::new(),
            journals_created: 0,
        }
    }
}

impl Display for ExecutionResult {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&crate::display::format_execution_result(self))
    }
}

impl From<&ExecutionContext> for ExpressionEvaluationContext {
    fn from(val: &ExecutionContext) -> Self {
        ExpressionEvaluationContext::new(
            val.effective_date,
            val.variables.clone(),
            val.entity_id.clone(),
        )
    }
}

pub struct StatementExecutor {
    expression_evaluator: Arc<ExpressionEvaluator>,
    storage: Arc<dyn StorageBackend>,
}

// The outer transaction belongs to the entire request. Only explicit FQL
// boundaries change context.transaction_id. Unwind them in reverse order on error.
struct ScriptTransaction<'a> {
    storage: &'a dyn StorageBackend,
    outer: Option<TransactionId>,
    context: ExecutionContext,
    // Drop runs before this guard releases the session, including on unwind.
    _session: Option<dblentry_core::transactions::SessionGuard<'a>>,
}

impl ScriptTransaction<'_> {
    fn commit(mut self, caller: &mut ExecutionContext) -> Result<(), EvaluationError> {
        if self.context.transaction_id.is_some() {
            return Err(EvaluationError::InvalidArgument(
                "BEGIN requires COMMIT or ROLLBACK".into(),
            ));
        }
        let id = self
            .outer
            .ok_or(crate::storage::StorageError::NoActiveTransaction)?;
        self.storage.commit_transaction(id)?;
        self.outer = None;
        std::mem::swap(caller, &mut self.context);
        Ok(())
    }

    fn rollback(mut self) -> Result<(), EvaluationError> {
        let id = self
            .outer
            .ok_or(crate::storage::StorageError::NoActiveTransaction)?;
        self.storage.rollback_transaction(id)?;
        self.outer = None;
        Ok(())
    }
}

impl Drop for ScriptTransaction<'_> {
    fn drop(&mut self) {
        for id in [self.context.transaction_id, self.outer]
            .into_iter()
            .flatten()
        {
            if let Err(error) = self.storage.rollback_transaction(id) {
                tracing::error!(id, %error, "Failed to roll back script");
            }
        }
    }
}

/// An interactive transaction pinned to the current thread. Unfinished work
/// rolls back before the guard releases the storage session.
#[must_use = "dropping the transaction rolls it back"]
pub struct ManualTransaction<'a> {
    executor: &'a StatementExecutor,
    caller: &'a mut ExecutionContext,
    script: ScriptTransaction<'a>,
}

impl ManualTransaction<'_> {
    /// A recoverable error rolls back the failing statement. If the database
    /// discards the transaction, the handle rejects all further statements.
    pub fn execute(&mut self, statement: &Statement) -> Result<ExecutionResult, EvaluationError> {
        let id = self
            .script
            .outer
            .ok_or(crate::storage::StorageError::NoActiveTransaction)?;
        if !self.script.storage.is_current_transaction(id) {
            return Err(crate::storage::StorageError::NoActiveTransaction.into());
        }
        if matches!(statement, Statement::Get(_) | Statement::UseEntity(_)) {
            // A PostgreSQL read error can abort the transaction too. Keep the
            // original snapshot and isolate the error inside a savepoint.
            return self
                .executor
                .transaction_inner(&mut self.script.context, None, |_, ctx| {
                    self.executor
                        .execute_statement(ctx, statement)
                        .map(TransactionOutcome::Commit)
                });
        }
        if self.script.context.entity_id != self.caller.entity_id {
            return Err(EvaluationError::InvalidArgument(
                "manual transactions can write only to the initial entity. Use execute_script for multiple entities".into(),
            ));
        }
        self.executor
            .execute_one(&mut self.script.context, statement)
    }

    pub fn commit(self) -> Result<(), EvaluationError> {
        self.script.commit(self.caller)
    }

    pub fn rollback(self) -> Result<(), EvaluationError> {
        self.script.rollback()
    }
}

pub(crate) enum TransactionOutcome<T> {
    Commit(T),
    Rollback(T),
}

impl StatementExecutor {
    pub fn new(
        expression_evaluator: Arc<ExpressionEvaluator>,
        storage: Arc<dyn StorageBackend>,
    ) -> Self {
        Self {
            expression_evaluator,
            storage,
        }
    }

    pub fn try_list_entities(&self) -> Result<Vec<Arc<str>>, dblentry_core::StorageError> {
        self.require_free_session()?;
        self.storage.try_list_entities()
    }

    pub fn list_entities(&self) -> Vec<Arc<str>> {
        self.try_list_entities().unwrap_or_default()
    }

    // Single-session locks are reentrant and PostgreSQL pins by thread. An
    // independent context on this thread must never inherit either session.
    fn require_free_session(&self) -> Result<(), crate::storage::StorageError> {
        if self.storage.session_in_use_on_current_thread() {
            return Err(crate::storage::StorageError::Other(
                "this thread already owns a storage session".into(),
            ));
        }
        Ok(())
    }

    /// Open a transaction spanning multiple interactive statements. The
    /// returned handle owns the session until commit, rollback or drop.
    /// Writes are limited to the initial entity to preserve a consistent
    /// entity lock order across sessions. Use execute_script when
    /// multiple write entities must be locked together.
    pub fn begin_transaction<'a>(
        &'a self,
        context: &'a mut ExecutionContext,
    ) -> Result<ManualTransaction<'a>, EvaluationError> {
        self.require_free_session()?;
        let script = self.start_transaction(context)?;
        // Establish PostgreSQL's repeatable-read snapshot before any queries.
        // Individual writes still acquire the initial entity's writer lock.
        self.storage.prepare_script(&[])?;
        Ok(ManualTransaction {
            executor: self,
            caller: context,
            script,
        })
    }

    /// Execute one independent statement. Submit explicit FQL boundaries
    /// together via execute_script or use begin_transaction for interactive work.
    pub fn execute(
        &self,
        context: &mut ExecutionContext,
        statement: &Statement,
    ) -> Result<ExecutionResult, EvaluationError> {
        self.require_free_session()?;
        self.execute_one(context, statement)
    }

    fn execute_one(
        &self,
        context: &mut ExecutionContext,
        statement: &Statement,
    ) -> Result<ExecutionResult, EvaluationError> {
        if context.transaction_id.is_some()
            || matches!(
                statement,
                Statement::Begin | Statement::Commit | Statement::Rollback
            )
        {
            return Err(EvaluationError::InvalidArgument(
                "use execute_script for BEGIN/COMMIT/ROLLBACK or begin_transaction for interactive work".into(),
            ));
        }
        if matches!(
            statement,
            Statement::Create(_) | Statement::Set(_) | Statement::Split(_)
        ) {
            if let Some(lock) = self.storage.atomic_write_lock() {
                let _session = lock.lock();
                return self.execute_statement(context, statement);
            }
        }
        // Other writes get their own atomic boundary. Inside a manual
        // transaction this is a savepoint, so errors preserve earlier work.
        if matches!(
            statement,
            Statement::Create(_)
                | Statement::Accrue(_)
                | Statement::Distribute(_)
                | Statement::Sell(_)
                | Statement::Split(_)
                | Statement::Set(_)
        ) {
            return self.transaction_inner(
                context,
                Some(std::slice::from_ref(statement)),
                |_, ctx| {
                    self.execute_statement(ctx, statement)
                        .map(TransactionOutcome::Commit)
                },
            );
        }
        self.execute_statement(context, statement)
    }

    fn execute_statement(
        &self,
        context: &mut ExecutionContext,
        statement: &Statement,
    ) -> Result<ExecutionResult, EvaluationError> {
        Ok(match statement {
            Statement::Create(c) => match c {
                CreateCommand::Account(a) => self.create_account(context, a)?,
                CreateCommand::Journal(j) => self.create_journal(context, j)?,
                CreateCommand::Rate(r) => self.create_rate(context, r)?,
                CreateCommand::Entity(name) => {
                    self.storage.create_entity(name)?;
                    tracing::debug!("Created entity: {}", name);
                    ExecutionResult::new()
                }
            },
            Statement::Get(get) => self.get(context, get)?,
            Statement::Accrue(accrue) => self.accrue(context, accrue)?,
            Statement::Distribute(distribute) => self.distribute(context, distribute)?,
            Statement::Sell(sell) => self.sell(context, sell)?,
            Statement::Split(split) => self.split(context, split)?,
            Statement::Set(s) => match s {
                SetCommand::Rate(r) => self.set_rate(context, r)?,
            },
            Statement::UseEntity(name) => {
                self.storage.require_entity(name)?;
                context.entity_id = name.clone();
                tracing::debug!("Switched to entity: {}", name);
                ExecutionResult::new()
            }
            Statement::Begin => {
                if context.transaction_id.is_some() {
                    return Err(EvaluationError::InvalidArgument(
                        "nested BEGIN is not supported".into(),
                    ));
                }
                context.transaction_id = Some(self.storage.begin_transaction()?);
                ExecutionResult::new()
            }
            Statement::Commit | Statement::Rollback => {
                let id = context
                    .transaction_id
                    .ok_or(crate::storage::StorageError::NoActiveTransaction)?;
                if matches!(statement, Statement::Commit) {
                    self.storage.commit_transaction(id)?;
                } else {
                    self.storage.rollback_transaction(id)?;
                }
                context.transaction_id = None;
                ExecutionResult::new()
            }
        })
    }

    /// Keep the entire synchronous batch, including the wait for its session,
    /// off the async workers serving HTTP, gRPC, and runtime timers.
    pub async fn execute_script_async(
        self: &Arc<Self>,
        context: &mut ExecutionContext,
        statements: Vec<Statement>,
    ) -> Result<Vec<ExecutionResult>, EvaluationError> {
        self.require_free_session()?;
        let executor = Arc::clone(self);
        let mut batch_context = context.clone();
        let (result, updated) = tokio::task::spawn_blocking(move || {
            let result = executor.execute_script(&mut batch_context, &statements);
            (result, batch_context)
        })
        .await
        .map_err(|error| {
            tracing::error!(%error, "Script worker failed");
            EvaluationError::Internal("Script worker failed".into())
        })?;
        *context = updated;
        result
    }

    /// Execute a batch atomically. Explicit transactions are scoped to the batch.
    pub fn execute_script(
        &self,
        context: &mut ExecutionContext,
        statements: &[Statement],
    ) -> Result<Vec<ExecutionResult>, EvaluationError> {
        self.transaction(context, statements, |_, ctx| {
            self.run_statements(ctx, statements)
                .map(TransactionOutcome::Commit)
        })
    }

    pub(crate) fn run_statements(
        &self,
        context: &mut ExecutionContext,
        statements: &[Statement],
    ) -> Result<Vec<ExecutionResult>, EvaluationError> {
        let mut results = Vec::with_capacity(statements.len());
        let mut block_start = 0;
        let mut previous = context.entity_id.clone();
        let mut discarded: Option<String> = None;
        for (index, statement) in statements.iter().enumerate() {
            match statement {
                Statement::Begin => {
                    block_start = index + 1;
                    previous = context.entity_id.clone();
                }
                Statement::UseEntity(_) => discarded = None,
                Statement::Create(CreateCommand::Entity(_))
                | Statement::Commit
                | Statement::Rollback => {}
                _ => {
                    if let Some(name) = &discarded {
                        return Err(
                            crate::storage::StorageError::EntityNotFound(name.clone()).into()
                        );
                    }
                }
            }
            results.push(self.execute_statement(context, statement)?);
            if matches!(statement, Statement::Rollback) {
                // Check the discarded block itself. A concurrent creator could
                // already have reused this name by the time we query storage.
                let removed = statements[block_start..index].iter().any(|s| {
                    matches!(s, Statement::Create(CreateCommand::Entity(name)) if name == &context.entity_id)
                });
                if removed {
                    // Return a live context to the caller, but never silently
                    // redirect the rest of this script to the previous book.
                    discarded = Some(context.entity_id.to_string());
                    context.entity_id = previous.clone();
                }
            }
        }
        Ok(results)
    }

    /// Include any request receipt in the same commit as the script.
    pub(crate) fn transaction<T>(
        &self,
        context: &mut ExecutionContext,
        statements: &[Statement],
        run: impl FnOnce(
            &dyn StorageBackend,
            &mut ExecutionContext,
        ) -> Result<TransactionOutcome<T>, EvaluationError>,
    ) -> Result<T, EvaluationError> {
        self.require_free_session()?;
        self.transaction_inner(context, Some(statements), run)
    }

    /// The outer keyed batch has already prepared its snapshot and writer locks.
    pub(crate) fn run_batch_entry(
        &self,
        context: &mut ExecutionContext,
        statements: &[Statement],
    ) -> Result<Vec<ExecutionResult>, EvaluationError> {
        self.transaction_inner(context, None, |_, ctx| {
            self.run_statements(ctx, statements)
                .map(TransactionOutcome::Commit)
        })
    }

    fn start_transaction(
        &self,
        context: &ExecutionContext,
    ) -> Result<ScriptTransaction<'_>, EvaluationError> {
        if context.transaction_id.is_some() {
            return Err(EvaluationError::General(
                "script requires a fresh transaction".into(),
            ));
        }
        let context = context.clone();
        let session = self.storage.script_lock().map(|lock| lock.lock());
        Ok(ScriptTransaction {
            storage: self.storage.as_ref(),
            outer: Some(self.storage.begin_transaction()?),
            context,
            _session: session,
        })
    }

    fn transaction_inner<T>(
        &self,
        context: &mut ExecutionContext,
        prepare: Option<&[Statement]>,
        run: impl FnOnce(
            &dyn StorageBackend,
            &mut ExecutionContext,
        ) -> Result<TransactionOutcome<T>, EvaluationError>,
    ) -> Result<T, EvaluationError> {
        let mut script = self.start_transaction(context)?;
        if let Some(statements) = prepare {
            let mut entity = context.entity_id.as_ref();
            let mut writers = std::collections::BTreeSet::new();
            for statement in statements {
                match statement {
                    Statement::UseEntity(name) => entity = name,
                    Statement::Get(_)
                    | Statement::Begin
                    | Statement::Commit
                    | Statement::Rollback => {}
                    _ => {
                        writers.insert(entity);
                    }
                }
            }
            self.storage
                .prepare_script(&writers.into_iter().collect::<Vec<_>>())?;
        }
        let results = match run(self.storage.as_ref(), &mut script.context)? {
            TransactionOutcome::Commit(value) => value,
            TransactionOutcome::Rollback(value) => {
                // A serialization conflict can leave PostgreSQL in the failed
                // transaction state. Roll back before reporting a retry.
                script.rollback()?;
                return Ok(value);
            }
        };
        script.commit(context)?;
        Ok(results)
    }

    fn create_journal(
        &self,
        context: &ExecutionContext,
        journal: &JournalExpression,
    ) -> Result<ExecutionResult, EvaluationError> {
        let mut eval_ctx: ExpressionEvaluationContext = context.into();

        let date = match self
            .expression_evaluator
            .evaluate_expression(&eval_ctx, &journal.date)?
        {
            DataValue::Date(d) => d,
            _ => return Err(EvaluationError::InvalidType),
        };

        eval_ctx.set_effective_date(date);

        let journal_amount = match self
            .expression_evaluator
            .evaluate_expression(&eval_ctx, &journal.amount)?
        {
            DataValue::Money(d) => d,
            DataValue::Int(i) => Decimal::from(i),
            _ => return Err(EvaluationError::InvalidType),
        };

        let command = CreateJournalCommand {
            date,
            description: match self
                .expression_evaluator
                .evaluate_expression(&eval_ctx, &journal.description)?
            {
                DataValue::String(s) => s,
                _ => return Err(EvaluationError::InvalidType),
            },
            amount: journal_amount,
            dimensions: {
                let mut dimensions = BTreeMap::new();
                for (k, v) in journal.dimensions.iter() {
                    dimensions.insert(
                        k.clone(),
                        Arc::new(
                            self.expression_evaluator
                                .evaluate_expression(&eval_ctx, v)?,
                        ),
                    );
                }
                dimensions
            },
            ledger_entries: self.build_ledger_entries(
                &eval_ctx,
                &journal.operations,
                journal_amount,
            )?,
        };

        self.storage.create_journal(&context.entity_id, &command)?;
        tracing::debug!("Created journal: {:?}", command);

        let mut result = ExecutionResult::new();
        result.journals_created += 1;
        Ok(result)
    }

    fn build_ledger_entries(
        &self,
        eval_ctx: &ExpressionEvaluationContext,
        operations: &Vec<LedgerOperation>,
        journal_amount: Decimal,
    ) -> Result<Vec<LedgerEntryCommand>, EvaluationError> {
        let mut entries = Vec::new();
        for op in operations {
            let cmd = match op {
                ast::LedgerOperation::Debit(op) => {
                    if let Some(us) = &op.unit_spec {
                        let units = match self
                            .expression_evaluator
                            .evaluate_expression(eval_ctx, &us.units)?
                        {
                            DataValue::Money(d) => d,
                            DataValue::Int(i) => Decimal::from(i),
                            _ => return Err(EvaluationError::InvalidType),
                        };
                        let price = match self
                            .expression_evaluator
                            .evaluate_expression(eval_ctx, &us.price)?
                        {
                            DataValue::Money(d) => d,
                            DataValue::Int(i) => Decimal::from(i),
                            _ => return Err(EvaluationError::InvalidType),
                        };
                        LedgerEntryCommand::Debit {
                            account_id: op.account.clone(),
                            amount: multiply_amount(units, price)?,
                            units: Some(units),
                        }
                    } else {
                        LedgerEntryCommand::Debit {
                            account_id: op.account.clone(),
                            amount: match &op.amount {
                                Some(amount) => match self
                                    .expression_evaluator
                                    .evaluate_expression(eval_ctx, amount)?
                                {
                                    DataValue::Money(d) => d,
                                    DataValue::Int(i) => Decimal::from(i),
                                    DataValue::Percentage(p) => multiply_amount(journal_amount, p)?,
                                    _ => return Err(EvaluationError::InvalidType),
                                },
                                None => journal_amount,
                            },
                            units: None,
                        }
                    }
                }
                ast::LedgerOperation::Credit(op) => {
                    if let Some(us) = &op.unit_spec {
                        let units = match self
                            .expression_evaluator
                            .evaluate_expression(eval_ctx, &us.units)?
                        {
                            DataValue::Money(d) => d,
                            DataValue::Int(i) => Decimal::from(i),
                            _ => return Err(EvaluationError::InvalidType),
                        };
                        let price = match self
                            .expression_evaluator
                            .evaluate_expression(eval_ctx, &us.price)?
                        {
                            DataValue::Money(d) => d,
                            DataValue::Int(i) => Decimal::from(i),
                            _ => return Err(EvaluationError::InvalidType),
                        };
                        LedgerEntryCommand::Credit {
                            account_id: op.account.clone(),
                            amount: multiply_amount(units, price)?,
                            units: Some(units),
                        }
                    } else {
                        LedgerEntryCommand::Credit {
                            account_id: op.account.clone(),
                            amount: match &op.amount {
                                Some(amount) => match self
                                    .expression_evaluator
                                    .evaluate_expression(eval_ctx, amount)?
                                {
                                    DataValue::Money(d) => d,
                                    DataValue::Int(i) => Decimal::from(i),
                                    DataValue::Percentage(p) => multiply_amount(journal_amount, p)?,
                                    _ => return Err(EvaluationError::InvalidType),
                                },
                                None => journal_amount,
                            },
                            units: None,
                        }
                    }
                }
            };

            entries.push(cmd);
        }
        Ok(entries)
    }

    fn create_account(
        &self,
        context: &ExecutionContext,
        account: &AccountExpression,
    ) -> Result<ExecutionResult, EvaluationError> {
        //let mut eval_ctx : ExpressionEvaluationContext = context.into();

        self.storage.create_account(&context.entity_id, account)?;

        tracing::debug!("Created account: {:?}", account);

        Ok(ExecutionResult::new())
    }

    fn create_rate(
        &self,
        context: &ExecutionContext,
        rate: &CreateRateExpression,
    ) -> Result<ExecutionResult, EvaluationError> {
        let cmd = CreateRateCommand {
            id: rate.id.clone(),
        };
        self.storage.create_rate(&context.entity_id, &cmd)?;
        tracing::debug!("Created rate: {:?}", rate);

        Ok(ExecutionResult::new())
    }

    fn set_rate(
        &self,
        context: &ExecutionContext,
        rate: &SetRateExpression,
    ) -> Result<ExecutionResult, EvaluationError> {
        let mut eval_ctx: ExpressionEvaluationContext = context.into();

        let date = match self
            .expression_evaluator
            .evaluate_expression(&eval_ctx, &rate.date)?
        {
            DataValue::Date(d) => d,
            _ => return Err(EvaluationError::InvalidType),
        };

        eval_ctx.set_effective_date(date);

        let cmd = SetRateCommand {
            id: rate.id.clone(),
            date,
            rate: match self
                .expression_evaluator
                .evaluate_expression(&eval_ctx, &rate.rate)?
            {
                DataValue::Money(d) => d,
                DataValue::Int(i) => Decimal::from(i),
                DataValue::Percentage(p) => p,
                _ => return Err(EvaluationError::InvalidType),
            },
        };
        self.storage.set_rate(&context.entity_id, &cmd)?;
        tracing::debug!("Set rate: {:?}", rate);

        Ok(ExecutionResult::new())
    }

    fn get(
        &self,
        context: &ExecutionContext,
        get: &GetExpression,
    ) -> Result<ExecutionResult, EvaluationError> {
        let eval_ctx: ExpressionEvaluationContext = context.into();
        let mut result = ExecutionResult::new();

        for expr in &get.elements {
            let (key, value) = self
                .expression_evaluator
                .evaluate_projection_field(&eval_ctx, expr)?;
            result.variables.insert(key.into(), value);
        }

        Ok(result)
    }

    fn accrue(
        &self,
        context: &ExecutionContext,
        accrue: &AccrueCommand,
    ) -> Result<ExecutionResult, EvaluationError> {
        let mut eval_ctx: ExpressionEvaluationContext = context.into();
        let mut result = ExecutionResult::new();

        let start_date = match self
            .expression_evaluator
            .evaluate_expression(&eval_ctx, &accrue.start_date)?
        {
            DataValue::Date(d) => d,
            _ => return Err(EvaluationError::InvalidType),
        };

        let end_date = match self
            .expression_evaluator
            .evaluate_expression(&eval_ctx, &accrue.end_date)?
        {
            DataValue::Date(d) => d,
            _ => return Err(EvaluationError::InvalidType),
        };

        let effective_date = match self
            .expression_evaluator
            .evaluate_expression(&eval_ctx, &accrue.into_journal.date)?
        {
            DataValue::Date(d) => d,
            _ => return Err(EvaluationError::InvalidType),
        };

        let description = match self
            .expression_evaluator
            .evaluate_expression(&eval_ctx, &accrue.into_journal.description)?
        {
            DataValue::String(s) => s,
            _ => return Err(EvaluationError::InvalidType),
        };

        eval_ctx.set_effective_date(effective_date);

        if end_date < start_date {
            return Err(EvaluationError::General(
                "ACCRUE: end date must be on or after start date".into(),
            ));
        }
        // Include carried balances in the first day, then apply only the
        // movements on each subsequent day. No per-borrower queries are needed.
        let mut movements = self.storage.get_accrual_movements(
            &context.entity_id,
            &accrue.account_id,
            &accrue.by_dimension,
            start_date,
            end_date,
        )?;
        // Order by the same (type, canonical value) used to persist dimensions.
        // This keeps 1, 1.0 and '1' distinct and fixes same-day journal order.
        let mut positions = BTreeMap::new();
        let mut dt = start_date;
        while dt <= end_date {
            let rate = self
                .storage
                .get_rate(&context.entity_id, &accrue.rate_id, dt)?;
            if let Some(changes) = movements.remove(&dt) {
                for (key, amount) in changes {
                    if !amount.is_zero() {
                        let position = positions
                            .entry(dblentry_core::dimensions::encode(&key)?)
                            .or_insert((key, Decimal::ZERO, Decimal::ZERO));
                        position.1 = add_amount(position.1, amount)?;
                    }
                }
            }
            for (_, balance, accrued) in positions.values_mut() {
                // Simple interest never earns interest within this accrual.
                let principal = match accrue.compounding {
                    None => Some(*balance),
                    Some(_) => balance.checked_add(*accrued),
                };
                *accrued = principal
                    .and_then(|base| base.checked_mul(rate))
                    .and_then(|interest| match accrue.compounding {
                        Some(Compounding::Daily) => interest.checked_div(dec!(365)),
                        _ => Some(interest),
                    })
                    .and_then(|interest| accrued.checked_add(interest))
                    .ok_or_else(|| {
                        EvaluationError::General("accrual exceeds decimal precision".into())
                    })?;
            }

            dt = match dt.next_day() {
                Some(d) => d,
                None => break,
            };
        }

        // Expressions may read balances that these journals will change.
        // Evaluate and validate every group before posting any of them.
        let mut journals = Vec::with_capacity(positions.len());
        for (dimension_value, _, amount) in positions.into_values() {
            let amount = amount.round_dp(2);
            if amount.is_zero() {
                continue;
            }
            let dimensions = {
                let mut dimensions = BTreeMap::new();
                dimensions.insert(accrue.by_dimension.clone(), dimension_value);
                dimensions
            };

            let journal = CreateJournalCommand {
                date: effective_date,
                description: description.clone(),
                amount,
                ledger_entries: self.build_ledger_entries(
                    &eval_ctx,
                    &accrue.into_journal.operations,
                    amount,
                )?,
                dimensions,
            };
            journal.validate_generated_amount()?;
            journals.push(journal);
        }
        for journal in journals {
            self.storage.create_journal(&context.entity_id, &journal)?;
            result.journals_created += 1;
        }

        Ok(result)
    }
    fn distribute(
        &self,
        context: &ExecutionContext,
        cmd: &DistributeCommand,
    ) -> Result<ExecutionResult, EvaluationError> {
        let eval_ctx: ExpressionEvaluationContext = context.into();
        let mut result = ExecutionResult::new();

        let start_date = match self
            .expression_evaluator
            .evaluate_expression(&eval_ctx, &cmd.start_date)?
        {
            DataValue::Date(d) => d,
            _ => return Err(EvaluationError::InvalidType),
        };

        let end_date = match self
            .expression_evaluator
            .evaluate_expression(&eval_ctx, &cmd.end_date)?
        {
            DataValue::Date(d) => d,
            _ => return Err(EvaluationError::InvalidType),
        };

        if end_date < start_date {
            return Err(EvaluationError::General(
                "DISTRIBUTE: end date must be on or after start date".into(),
            ));
        }

        let total_amount = match self
            .expression_evaluator
            .evaluate_expression(&eval_ctx, &cmd.amount)?
        {
            DataValue::Money(d) => d,
            DataValue::Int(i) => Decimal::from(i),
            _ => return Err(EvaluationError::InvalidType),
        };

        if total_amount == Decimal::ZERO {
            return Err(EvaluationError::General(
                "DISTRIBUTE: amount must not be zero".into(),
            ));
        }

        let description = match self
            .expression_evaluator
            .evaluate_expression(&eval_ctx, &cmd.description)?
        {
            DataValue::String(s) => s,
            _ => return Err(EvaluationError::InvalidType),
        };

        let dimensions = {
            let mut dims = BTreeMap::new();
            for (k, v) in cmd.dimensions.iter() {
                dims.insert(
                    k.clone(),
                    Arc::new(
                        self.expression_evaluator
                            .evaluate_expression(&eval_ctx, v)?,
                    ),
                );
            }
            dims
        };

        let periods = generate_periods(start_date, end_date, &cmd.period)?;
        let weight = if cmd.prorate {
            (end_date - start_date).whole_days() + 1
        } else {
            periods.len() as i64
        };
        let mut allocated = Decimal::ZERO;
        for (i, (_, pe)) in periods.iter().enumerate() {
            let elapsed = if cmd.prorate {
                (*pe - start_date).whole_days() + 1
            } else {
                i as i64 + 1
            };
            let target =
                dblentry_core::decimal::distribution_target(total_amount, elapsed, weight)?;
            let period_amount = add_amount(target, -allocated)?;
            allocated = target;
            let mut period_eval_ctx = eval_ctx.clone();
            period_eval_ctx.set_effective_date(*pe);

            let journal = CreateJournalCommand {
                date: *pe,
                description: description.clone(),
                amount: period_amount,
                ledger_entries: self.build_ledger_entries(
                    &period_eval_ctx,
                    &cmd.operations,
                    period_amount,
                )?,
                dimensions: dimensions.clone(),
            };
            journal.validate_generated_amount()?;
            self.storage.create_journal(&context.entity_id, &journal)?;
            result.journals_created += 1;
        }

        Ok(result)
    }

    fn sell(
        &self,
        context: &ExecutionContext,
        sell: &SellCommand,
    ) -> Result<ExecutionResult, EvaluationError> {
        let eval_ctx: ExpressionEvaluationContext = context.into();

        let units = match self
            .expression_evaluator
            .evaluate_expression(&eval_ctx, &sell.units)?
        {
            DataValue::Money(d) => d,
            DataValue::Int(i) => Decimal::from(i),
            _ => return Err(EvaluationError::InvalidType),
        };

        let price = match self
            .expression_evaluator
            .evaluate_expression(&eval_ctx, &sell.price)?
        {
            DataValue::Money(d) => d,
            DataValue::Int(i) => Decimal::from(i),
            _ => return Err(EvaluationError::InvalidType),
        };

        let date = match self
            .expression_evaluator
            .evaluate_expression(&eval_ctx, &sell.date)?
        {
            DataValue::Date(d) => d,
            _ => return Err(EvaluationError::InvalidType),
        };

        let description = match self
            .expression_evaluator
            .evaluate_expression(&eval_ctx, &sell.description)?
        {
            DataValue::String(s) => s,
            _ => return Err(EvaluationError::InvalidType),
        };

        // Validate the aggregate proceeds even when several postings are needed.
        multiply_amount(units, price)?;

        // Evaluate dimensions for the SELL
        let mut dim_map = BTreeMap::new();
        for (key, expr) in &sell.dimensions {
            let val = self
                .expression_evaluator
                .evaluate_expression(&eval_ctx, expr)?;
            dim_map.insert(key.clone(), Arc::new(val));
        }

        // Both destinations must accept money, even on a break-even sale
        // that would otherwise omit the gain/loss leg.
        for id in [&sell.proceeds_account, &sell.gain_loss_account] {
            if self
                .storage
                .try_get_unit_rate_id(&context.entity_id, id)?
                .is_some()
            {
                return Err(EvaluationError::InvalidArgument(format!(
                    "SELL destination @{id} must not track units"
                )));
            }
        }

        let sale = self.storage.deplete_with_allocations(
            &context.entity_id,
            &sell.account,
            Some(date),
            units,
            &sell.method,
            &dim_map,
        )?;
        // The filter selects lots. Post the cash, carrying cost and gain
        // to the exact dimensions of each consumed group, including any
        // additional dimensions the filter did not specify.
        let mut result = ExecutionResult::new();
        for portion in sale.portions {
            let proceeds = multiply_amount(portion.units, price)?;
            let cost_basis = portion.cost;
            let gain_or_loss = add_amount(proceeds, -cost_basis)?;

            let mut entries = vec![
                LedgerEntryCommand::Debit {
                    account_id: sell.proceeds_account.clone(),
                    amount: proceeds,
                    units: None,
                },
                LedgerEntryCommand::SaleCredit {
                    account_id: sell.account.clone(),
                    amount: cost_basis,
                },
            ];

            if gain_or_loss > dec!(0) {
                entries.push(LedgerEntryCommand::Credit {
                    account_id: sell.gain_loss_account.clone(),
                    amount: gain_or_loss,
                    units: None,
                });
            } else if gain_or_loss < dec!(0) {
                entries.push(LedgerEntryCommand::Debit {
                    account_id: sell.gain_loss_account.clone(),
                    amount: gain_or_loss.abs(),
                    units: None,
                });
            }

            let command = CreateJournalCommand {
                date,
                description: description.clone(),
                amount: proceeds,
                dimensions: portion.dimensions,
                ledger_entries: entries,
            };

            self.storage.create_journal(&context.entity_id, &command)?;

            result.journals_created += 1;
        }
        Ok(result)
    }

    fn split(
        &self,
        context: &ExecutionContext,
        split: &SplitCommand,
    ) -> Result<ExecutionResult, EvaluationError> {
        let eval_ctx: ExpressionEvaluationContext = context.into();

        let new_units = match self
            .expression_evaluator
            .evaluate_expression(&eval_ctx, &split.new_units)?
        {
            DataValue::Money(d) => d,
            DataValue::Int(i) => Decimal::from(i),
            _ => return Err(EvaluationError::InvalidType),
        };

        let old_units = match self
            .expression_evaluator
            .evaluate_expression(&eval_ctx, &split.old_units)?
        {
            DataValue::Money(d) => d,
            DataValue::Int(i) => Decimal::from(i),
            _ => return Err(EvaluationError::InvalidType),
        };

        if old_units == dec!(0) {
            return Err(EvaluationError::DivideByZero);
        }

        if new_units <= Decimal::ZERO || old_units <= Decimal::ZERO {
            return Err(EvaluationError::InvalidArgument(
                "split quantities must be positive".into(),
            ));
        }
        let date = match self
            .expression_evaluator
            .evaluate_expression(&eval_ctx, &split.date)?
        {
            DataValue::Date(date) => date,
            _ => return Err(EvaluationError::InvalidType),
        };
        self.storage.split_lots_at(
            &context.entity_id,
            &split.account,
            Some(date),
            new_units,
            old_units,
            None,
        )?;

        Ok(ExecutionResult::new())
    }
}

/// Generate a list of (period_start, period_end) date tuples for the given range and frequency.
fn generate_periods(
    start: Date,
    end: Date,
    period: &Period,
) -> Result<Vec<(Date, Date)>, EvaluationError> {
    use time::Month::*;
    let mut periods = Vec::new();
    let mut cursor = start;
    while cursor <= end {
        // Use the current year's last day of the period, even in December 9999.
        let month = match period {
            Period::Monthly => cursor.month(),
            Period::Quarterly => match cursor.month() {
                January | February | March => March,
                April | May | June => June,
                July | August | September => September,
                October | November | December => December,
            },
            Period::Yearly => December,
        };
        let last = time::util::days_in_year_month(cursor.year(), month);
        let period_end = Date::from_calendar_date(cursor.year(), month, last)
            .map_err(|e| EvaluationError::InvalidArgument(e.to_string()))?
            .min(end);
        periods.push((cursor, period_end));
        let Some(next) = period_end.next_day() else {
            break;
        };
        cursor = next;
    }
    Ok(periods)
}
