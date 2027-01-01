use std::sync::Arc;

use tonic::{Request, Response, Status};

use crate::{
    ast::{CreateCommand, Statement},
    auth::CallerScope,
    display::{format_data_value, format_execution_result},
    evaluator::{EvaluationError, QueryVariables},
    idempotency::{IdempotencyStore, Outcome, RequestKey},
    lexer,
    models::DataValue,
    statement_executor::{ExecutionContext, StatementExecutor},
    storage::{StorageBackend, DEFAULT_ENTITY},
};

pub mod pb {
    #![allow(clippy::result_large_err, clippy::double_must_use)]
    tonic::include_proto!("dblentry.v1");
}

use pb::dbl_entry_server::DblEntry;

/// Escape a string value for safe interpolation into FQL single-quoted literals.
fn escape_fql(s: &str) -> String {
    s.replace('\'', "''")
}

/// Validate that a value contains only safe identifier characters.
fn is_safe_identifier(s: &str) -> bool {
    !s.is_empty()
        && s.chars()
            .all(|c| c.is_alphanumeric() || c == '_' || c == '-')
}

#[allow(clippy::result_large_err)]
fn validate_identifier(s: &str, field: &str) -> Result<(), Status> {
    if !is_safe_identifier(s) {
        return Err(Status::invalid_argument(format!(
            "Invalid {}: must be alphanumeric",
            field
        )));
    }
    Ok(())
}

/// Returns the entity_id to use, defaulting to DEFAULT_ENTITY if empty.
fn resolve_entity_id(entity_id: &str) -> &str {
    if entity_id.is_empty() {
        DEFAULT_ENTITY
    } else {
        entity_id
    }
}

#[allow(clippy::result_large_err)]
fn retry_key<T: serde::Serialize>(
    request: &Request<T>,
    method: &str,
) -> Result<Option<RequestKey>, Status> {
    let mut headers = request.metadata().get_all("idempotency-key").iter();
    let Some(value) = headers.next() else {
        return Ok(None);
    };
    let key = value
        .to_str()
        .ok()
        .filter(|k| !k.trim().is_empty() && headers.next().is_none())
        .ok_or_else(|| Status::invalid_argument("Expected one non-empty idempotency-key"))?;
    // The gRPC listener has no authenticated principal. Keep its anonymous
    // namespace separate from HTTP. Canonicalize unordered protobuf maps.
    let mut body = serde_json::to_value((method, request.get_ref()))
        .map_err(|_| Status::internal("Invalid request"))?;
    body.sort_all_objects();
    Ok(Some(RequestKey::tagged(
        &CallerScope([1; 32]),
        key,
        &body.to_string(),
        3,
    )))
}

fn script_response(
    results: &[crate::statement_executor::ExecutionResult],
) -> pb::ExecuteFqlResponse {
    pb::ExecuteFqlResponse {
        success: true,
        results: results
            .iter()
            .map(format_execution_result)
            .filter(|s| !s.trim().is_empty())
            .collect(),
        error: String::new(),
        statements_executed: results.len() as i32,
        journals_created: results.iter().map(|r| r.journals_created as i32).sum(),
    }
}

// ExecuteFql historically reports script errors in its response body. Typed
// mutations use gRPC status codes. Neither failure creates a receipt.
#[allow(clippy::result_large_err)]
fn script_failure(
    error: EvaluationError,
    raw: bool,
) -> Result<Response<pb::ExecuteFqlResponse>, Status> {
    if raw {
        Ok(Response::new(pb::ExecuteFqlResponse {
            error: crate::api::public_error(&error),
            ..Default::default()
        }))
    } else {
        Err(rpc_error(error))
    }
}

fn rpc_error(error: EvaluationError) -> Status {
    let message = crate::api::public_error(&error);
    match crate::api::evaluation_status(&error).as_u16() {
        400 => Status::invalid_argument(message),
        404 => Status::not_found(message),
        409 => Status::already_exists(message),
        422 => Status::failed_precondition(message),
        _ => Status::internal(message),
    }
}

pub struct DblEntryService {
    executor: Arc<StatementExecutor>,
    storage: Arc<dyn StorageBackend>,
    store: Arc<IdempotencyStore>,
}

impl DblEntryService {
    pub fn new(executor: Arc<StatementExecutor>, storage: Arc<dyn StorageBackend>) -> Self {
        Self::with_store(executor, storage, Arc::new(IdempotencyStore::new(86400)))
    }

    pub fn with_store(
        executor: Arc<StatementExecutor>,
        storage: Arc<dyn StorageBackend>,
        store: Arc<IdempotencyStore>,
    ) -> Self {
        Self {
            executor,
            storage,
            store,
        }
    }

    #[allow(clippy::result_large_err)]
    async fn write_fql(
        &self,
        fql: &str,
        entity: &str,
        key: Option<RequestKey>,
    ) -> Result<Response<pb::ExecuteFqlResponse>, Status> {
        let stmts = lexer::parse(fql).map_err(|e| Status::invalid_argument(e.to_string()))?;
        self.write(stmts, entity, key, false).await
    }

    #[allow(clippy::result_large_err)]
    async fn write(
        &self,
        stmts: Vec<Statement>,
        entity: &str,
        key: Option<RequestKey>,
        raw: bool,
    ) -> Result<Response<pb::ExecuteFqlResponse>, Status> {
        let mut ctx = ExecutionContext::new(
            time::OffsetDateTime::now_utc().date(),
            QueryVariables::new(),
        );
        ctx.entity_id = Arc::from(resolve_entity_id(entity));
        let Some(key) = key else {
            return match self.executor.execute_script_async(&mut ctx, stmts).await {
                Ok(results) => Ok(Response::new(script_response(&results))),
                Err(e) => script_failure(e, raw),
            };
        };
        let exec = self.executor.clone();
        let store = self.store.clone();
        let outcome = tokio::task::spawn_blocking(move || {
            let render = |results: &[crate::statement_executor::ExecutionResult]| {
                serde_json::to_value(script_response(results))
                    .map_err(|e| EvaluationError::Internal(e.to_string()))
            };
            store.execute(&exec, &mut ctx, &stmts, &key, render)
        })
        .await
        .map_err(|_| Status::internal("Script worker failed"))?;
        let replay = matches!(outcome, Ok(Outcome::Replay(_)));
        let body = match outcome {
            Ok(Outcome::New(body) | Outcome::Replay(body)) => body,
            Ok(Outcome::Busy) => return Err(Status::aborted("Request in progress")),
            Ok(Outcome::Conflict) => {
                return Err(Status::already_exists(
                    "Idempotency key already used with a different request",
                ))
            }
            Err(e) => return script_failure(e, raw),
        };
        let mut response = Response::new(
            serde_json::from_value(body)
                .map_err(|_| Status::internal("Invalid stored response"))?,
        );
        if replay {
            response
                .metadata_mut()
                .insert("idempotency-replayed", "true".parse().unwrap());
        }
        Ok(response)
    }

    #[allow(clippy::result_large_err)]
    async fn execute_fql_with_entity(
        &self,
        fql: &str,
        entity_id: &str,
    ) -> Result<Vec<crate::statement_executor::ExecutionResult>, Status> {
        let statements = lexer::parse(fql)
            .map_err(|e| Status::invalid_argument(format!("Parse error: {}", e)))?;

        let eff_date = time::OffsetDateTime::now_utc().date();
        let mut context = ExecutionContext::new(eff_date, QueryVariables::new());
        context.entity_id = Arc::from(resolve_entity_id(entity_id));

        self.executor
            .execute_script_async(&mut context, statements)
            .await
            .map_err(rpc_error)
    }
}

#[tonic::async_trait]
impl DblEntry for DblEntryService {
    async fn execute_fql(
        &self,
        request: Request<pb::ExecuteFqlRequest>,
    ) -> Result<Response<pb::ExecuteFqlResponse>, Status> {
        let key = retry_key(&request, "ExecuteFql")?;
        let req = request.into_inner();
        let statements = match lexer::parse(&req.query) {
            Ok(s) => s,
            Err(e) => {
                return Ok(Response::new(pb::ExecuteFqlResponse {
                    error: format!("Parse error: {e}"),
                    ..Default::default()
                }))
            }
        };
        self.write(statements, &req.entity_id, key, true).await
    }

    async fn create_entity(
        &self,
        request: Request<pb::CreateEntityRequest>,
    ) -> Result<Response<pb::CreateEntityResponse>, Status> {
        let key = retry_key(&request, "CreateEntity")?;
        let entity = Statement::Create(CreateCommand::Entity(request.into_inner().name.into()));
        Ok(self
            .write(vec![entity], DEFAULT_ENTITY, key, false)
            .await?
            .map(|_| pb::CreateEntityResponse { success: true }))
    }

    async fn list_entities(
        &self,
        _request: Request<pb::ListEntitiesRequest>,
    ) -> Result<Response<pb::ListEntitiesResponse>, Status> {
        let storage = self.storage.clone();
        let entities: Vec<String> =
            tokio::task::spawn_blocking(move || storage.try_list_entities())
                .await
                .map_err(|_| Status::internal("entity worker failed"))?
                .map_err(|_| Status::internal("entity lookup failed"))?
                .iter()
                .map(|e| e.to_string())
                .collect();
        Ok(Response::new(pb::ListEntitiesResponse { entities }))
    }

    async fn create_account(
        &self,
        request: Request<pb::CreateAccountRequest>,
    ) -> Result<Response<pb::CreateAccountResponse>, Status> {
        let key = retry_key(&request, "CreateAccount")?;
        let req = request.into_inner();
        validate_identifier(&req.id, "account ID")?;
        validate_identifier(&req.account_type, "account type")?;
        let fql = format!(
            "CREATE ACCOUNT @{} {}",
            req.id,
            req.account_type.to_uppercase()
        );
        Ok(self
            .write_fql(&fql, &req.entity_id, key)
            .await?
            .map(|_| pb::CreateAccountResponse { success: true }))
    }

    async fn list_accounts(
        &self,
        request: Request<pb::ListAccountsRequest>,
    ) -> Result<Response<pb::ListAccountsResponse>, Status> {
        let req = request.into_inner();
        let fql = "GET trial_balance(2099-12-31) AS accounts";
        let results = self.execute_fql_with_entity(fql, &req.entity_id).await?;

        let mut accounts = Vec::new();
        if let Some(result) = results.last() {
            if let Some(DataValue::TrialBalance(items)) = result.variables.get("accounts") {
                for item in items {
                    accounts.push(pb::AccountInfo {
                        id: item.account_id.to_string(),
                        account_type: format!("{:?}", item.account_type),
                    });
                }
            }
        }

        Ok(Response::new(pb::ListAccountsResponse { accounts }))
    }

    async fn get_balance(
        &self,
        request: Request<pb::GetBalanceRequest>,
    ) -> Result<Response<pb::GetBalanceResponse>, Status> {
        let req = request.into_inner();
        validate_identifier(&req.account_id, "account ID")?;
        let dim = match (&req.dimension_key, &req.dimension_value) {
            (Some(k), Some(v)) => {
                validate_identifier(k, "dimension key")?;
                format!(", {}='{}'", k, escape_fql(v))
            }
            _ => String::new(),
        };
        let fql = format!(
            "GET balance(@{}, {}{}) AS result",
            req.account_id, req.date, dim
        );
        let results = self.execute_fql_with_entity(&fql, &req.entity_id).await?;

        let balance = results
            .last()
            .and_then(|r| r.variables.get("result"))
            .map(|v| match v {
                DataValue::Money(m) => m.to_string(),
                other => format_data_value(other),
            })
            .unwrap_or_else(|| "0".to_string());

        Ok(Response::new(pb::GetBalanceResponse { balance }))
    }

    async fn get_statement(
        &self,
        request: Request<pb::GetStatementRequest>,
    ) -> Result<Response<pb::GetStatementResponse>, Status> {
        let req = request.into_inner();
        validate_identifier(&req.account_id, "account ID")?;
        let dim = match (&req.dimension_key, &req.dimension_value) {
            (Some(k), Some(v)) => {
                validate_identifier(k, "dimension key")?;
                format!(", {}='{}'", k, escape_fql(v))
            }
            _ => String::new(),
        };
        let fql = format!(
            "GET statement(@{}, {}, {}{}) AS result",
            req.account_id, req.from_date, req.to_date, dim
        );
        let results = self.execute_fql_with_entity(&fql, &req.entity_id).await?;

        let mut transactions = Vec::new();
        if let Some(result) = results.last() {
            if let Some(DataValue::Statement(txns)) = result.variables.get("result") {
                for txn in txns {
                    transactions.push(pb::StatementTransaction {
                        date: format!("{}", txn.date),
                        description: txn.description.to_string(),
                        amount: txn.amount.to_string(),
                        balance: txn.balance.to_string(),
                    });
                }
            }
        }

        Ok(Response::new(pb::GetStatementResponse { transactions }))
    }

    async fn get_trial_balance(
        &self,
        request: Request<pb::GetTrialBalanceRequest>,
    ) -> Result<Response<pb::GetTrialBalanceResponse>, Status> {
        let req = request.into_inner();
        let fql = format!("GET trial_balance({}) AS result", req.date);
        let results = self
            .execute_fql_with_entity(fql.as_str(), &req.entity_id)
            .await?;

        let mut items = Vec::new();
        if let Some(result) = results.last() {
            if let Some(DataValue::TrialBalance(tb_items)) = result.variables.get("result") {
                for item in tb_items {
                    items.push(pb::TrialBalanceItem {
                        account_id: item.account_id.to_string(),
                        account_type: format!("{:?}", item.account_type),
                        balance: item.balance.to_string(),
                    });
                }
            }
        }

        Ok(Response::new(pb::GetTrialBalanceResponse { items }))
    }

    async fn create_rate(
        &self,
        request: Request<pb::CreateRateRequest>,
    ) -> Result<Response<pb::CreateRateResponse>, Status> {
        let key = retry_key(&request, "CreateRate")?;
        let req = request.into_inner();
        validate_identifier(&req.id, "rate ID")?;
        let fql = format!("CREATE RATE {}", req.id);
        Ok(self
            .write_fql(&fql, &req.entity_id, key)
            .await?
            .map(|_| pb::CreateRateResponse { success: true }))
    }

    async fn set_rate(
        &self,
        request: Request<pb::SetRateRequest>,
    ) -> Result<Response<pb::SetRateResponse>, Status> {
        let key = retry_key(&request, "SetRate")?;
        let req = request.into_inner();
        validate_identifier(&req.rate_id, "rate ID")?;
        let fql = format!("SET RATE {} {} {}", req.rate_id, req.value, req.date);
        Ok(self
            .write_fql(&fql, &req.entity_id, key)
            .await?
            .map(|_| pb::SetRateResponse { success: true }))
    }

    async fn create_journal(
        &self,
        request: Request<pb::CreateJournalRequest>,
    ) -> Result<Response<pb::CreateJournalResponse>, Status> {
        let key = retry_key(&request, "CreateJournal")?;
        let req = request.into_inner();
        for op in &req.operations {
            validate_identifier(&op.account, "account ID")?;
            validate_identifier(&op.op_type, "operation type")?;
        }
        for k in req.dimensions.keys() {
            validate_identifier(k, "dimension key")?;
        }
        let mut fql = format!(
            "CREATE JOURNAL {}, {}, '{}'",
            req.date,
            req.amount,
            escape_fql(&req.description)
        );

        if !req.dimensions.is_empty() {
            let dims: Vec<String> = req
                .dimensions
                .iter()
                .map(|(k, v)| format!("{}='{}'", k, escape_fql(v)))
                .collect();
            fql.push_str(&format!(" FOR {}", dims.join(", ")));
        }

        let ops: Vec<String> = req
            .operations
            .iter()
            .map(|op| {
                let mut s = format!("{} @{}", op.op_type.to_uppercase(), op.account);
                if let Some(ref amt) = op.amount {
                    s.push_str(&format!(" {}", amt));
                }
                s
            })
            .collect();
        fql.push_str(&format!(" {}", ops.join(", ")));

        Ok(self
            .write_fql(&fql, &req.entity_id, key)
            .await?
            .map(|_| pb::CreateJournalResponse { success: true }))
    }

    async fn health(
        &self,
        _request: Request<pb::HealthRequest>,
    ) -> Result<Response<pb::HealthResponse>, Status> {
        Ok(Response::new(pb::HealthResponse {
            status: "ok".to_string(),
            version: env!("CARGO_PKG_VERSION").to_string(),
        }))
    }
}
