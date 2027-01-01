use std::sync::Arc;

use axum::{
    extract::{DefaultBodyLimit, Path, Query, State},
    http::StatusCode,
    middleware,
    response::IntoResponse,
    routing::{get, post},
    Extension, Json, Router,
};
use clap::Parser;
use dblentry::api::v1::handlers::batch_fql_handler;
use dblentry::api::v1::handlers::fql_handler_v1;
use dblentry::api::v1::nl::{nl_handler, NlState};
use dblentry::api::v1::schema::{schema_entity, schema_overview, SchemaState};
use dblentry::api::v1::spec::fql_spec_handler;
use dblentry::api::{evaluation_status, public_error};
use dblentry::auth::auth_middleware;
use dblentry::config::{Backend, CliArgs, Config};
use dblentry::functions::{Statement, TrialBalance};
use dblentry::grpc::{pb::dbl_entry_server::DblEntryServer, DblEntryService};
use dblentry::idempotency::IdempotencyStore;
use dblentry::{
    display::format_execution_result,
    evaluator::{ExpressionEvaluator, QueryVariables},
    function_registry::{Function, FunctionRegistry},
    functions::{
        Abs, AccountCount, Balance, Convert, CostBasis, FxRate, IncomeStatement, Lots, MarketValue,
        Max, Min, Round, Units, UnrealizedGain,
    },
    lexer,
    statement_executor::{ExecutionContext, StatementExecutor},
    storage::{StorageBackend, DEFAULT_ENTITY},
};
use dblentry_memory::InMemoryStorage;
use dblentry_postgres::PostgresStorage;
use dblentry_sqlite::SqliteStorage;
use metrics::{counter, histogram};
use metrics_exporter_prometheus::PrometheusBuilder;
use serde::{Deserialize, Serialize};
use tracing_subscriber::{fmt, EnvFilter};

#[derive(Deserialize)]
struct CreateEntityRestRequest {
    name: String,
}

use dblentry::api::{TextFqlMetadata, TextFqlResponse};

struct DblEntryFqlEngine {
    executor: Arc<StatementExecutor>,
}

impl dblentry_mcp::FqlEngine for DblEntryFqlEngine {
    fn execute_fql(
        &self,
        fql: &str,
        entity: Option<&str>,
    ) -> Result<Vec<dblentry_mcp::FqlResult>, String> {
        let statements = lexer::parse(fql).map_err(|e| format!("Parse error: {}", e))?;
        let eff_date = time::OffsetDateTime::now_utc().date();
        let mut context = ExecutionContext::new(eff_date, QueryVariables::new());
        if let Some(entity) = entity {
            context.entity_id = Arc::from(entity);
        }
        self.executor
            .execute_script(&mut context, &statements)
            .map(|results| {
                results
                    .iter()
                    .map(|r| dblentry_mcp::FqlResult {
                        output: format_execution_result(r),
                        journals_created: r.journals_created,
                    })
                    .collect()
            })
            .map_err(|e| format!("{}", e))
    }
}

#[derive(Serialize)]
struct HealthResponse {
    status: &'static str,
    version: &'static str,
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let cli = CliArgs::parse();
    let config = Config::load(&cli)?;

    // Initialize tracing
    let filter =
        EnvFilter::try_new(&config.logging.level).unwrap_or_else(|_| EnvFilter::new("info"));

    // In MCP mode stdout carries the protocol, so logs must go to stderr.
    if cli.mcp {
        if config.logging.json {
            fmt()
                .json()
                .with_env_filter(filter)
                .with_writer(std::io::stderr)
                .init();
        } else {
            fmt()
                .with_env_filter(filter)
                .with_writer(std::io::stderr)
                .init();
        }
    } else if config.logging.json {
        fmt().json().with_env_filter(filter).init();
    } else {
        fmt().with_env_filter(filter).init();
    }

    let storage: Arc<dyn StorageBackend> = match config.storage.backend {
        Backend::Sqlite => {
            tracing::info!(path = %config.storage.sqlite_path, "Using SQLite storage backend");
            Arc::new(SqliteStorage::new(&config.storage.sqlite_path)?)
        }
        Backend::Postgres => {
            tracing::info!("Using PostgreSQL storage backend");
            Arc::new(PostgresStorage::with_pool_size(
                &config.storage.postgres_url,
                config.storage.postgres_pool_size,
            )?)
        }
        Backend::Memory => {
            tracing::info!("Using in-memory storage backend");
            Arc::new(InMemoryStorage::new())
        }
    };

    // Install Prometheus metrics recorder
    let prom_handle = PrometheusBuilder::new()
        .install_recorder()
        .expect("failed to install Prometheus recorder");

    let function_registry = FunctionRegistry::new();
    function_registry.register_function(
        "balance",
        Function::Scalar(Arc::new(Balance::new(storage.clone()))),
    );
    function_registry.register_function(
        "statement",
        Function::Scalar(Arc::new(Statement::new(storage.clone()))),
    );
    function_registry.register_function(
        "trial_balance",
        Function::Scalar(Arc::new(TrialBalance::new(storage.clone()))),
    );
    function_registry.register_function(
        "income_statement",
        Function::Scalar(Arc::new(IncomeStatement::new(storage.clone()))),
    );
    function_registry.register_function(
        "account_count",
        Function::Scalar(Arc::new(AccountCount::new(storage.clone()))),
    );
    function_registry.register_function(
        "convert",
        Function::Scalar(Arc::new(Convert::new(storage.clone()))),
    );
    function_registry.register_function(
        "fx_rate",
        Function::Scalar(Arc::new(FxRate::new(storage.clone()))),
    );
    function_registry.register_function("round", Function::Scalar(Arc::new(Round)));
    function_registry.register_function("abs", Function::Scalar(Arc::new(Abs)));
    function_registry.register_function("min", Function::Scalar(Arc::new(Min)));
    function_registry.register_function("max", Function::Scalar(Arc::new(Max)));
    function_registry.register_function(
        "units",
        Function::Scalar(Arc::new(Units::new(storage.clone()))),
    );
    function_registry.register_function(
        "market_value",
        Function::Scalar(Arc::new(MarketValue::new(storage.clone()))),
    );
    function_registry.register_function(
        "unrealized_gain",
        Function::Scalar(Arc::new(UnrealizedGain::new(storage.clone()))),
    );
    function_registry.register_function(
        "cost_basis",
        Function::Scalar(Arc::new(CostBasis::new(storage.clone()))),
    );
    function_registry.register_function(
        "lots",
        Function::Scalar(Arc::new(Lots::new(storage.clone()))),
    );
    let function_registry = Arc::new(function_registry);
    let expression_evaluator = Arc::new(ExpressionEvaluator::new(
        function_registry.clone(),
        storage.clone(),
    ));
    let exec = StatementExecutor::new(expression_evaluator, storage.clone());
    let state = Arc::new(exec);

    if cli.mcp {
        tracing::info!("Starting DblEntry MCP server over stdio");
        let engine = Arc::new(DblEntryFqlEngine {
            executor: state.clone(),
        });
        dblentry_mcp::run_mcp_stdio(engine, storage.clone()).await?;
        return Ok(());
    }

    let auth_config = Arc::new(config.auth.clone());

    let idempotency_store = Arc::new(IdempotencyStore::new(86400));
    let receipt_storage = storage.clone();
    let idem_clone = idempotency_store.clone();
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(std::time::Duration::from_secs(300));
        loop {
            interval.tick().await;
            idem_clone.cleanup_expired();
            let storage = receipt_storage.clone();
            if let Err(error) = tokio::task::spawn_blocking(move || {
                if let Some(log) = storage.request_log() {
                    if let Err(error) = log.purge(time::OffsetDateTime::now_utc().unix_timestamp())
                    {
                        tracing::warn!(%error, "Failed to purge expired idempotency receipts");
                    }
                }
            })
            .await
            {
                tracing::warn!(%error, "Receipt cleanup worker failed");
            }
        }
    });

    // Protected routes (auth middleware applied)
    let protected = Router::new()
        .route("/fql", post(fql_handler))
        .route("/api/v1/fql", post(fql_handler_v1))
        .route("/api/v1/fql/batch", post(batch_fql_handler))
        .route("/api/v1/fql/spec", get(fql_spec_handler))
        .route("/api/v1/nl", post(nl_handler))
        .route(
            "/api/accounts",
            post(rest_create_account).get(rest_list_accounts),
        )
        .route("/api/accounts/:id/balance", get(rest_get_balance))
        .route("/api/accounts/:id/statement", get(rest_get_statement))
        .route("/api/rates", post(rest_create_rate))
        .route("/api/rates/:id", post(rest_set_rate))
        .route("/api/journals", post(rest_create_journal))
        .route("/api/trial-balance", get(rest_trial_balance))
        .route(
            "/api/entities",
            get(rest_list_entities).post(rest_create_entity),
        )
        .route("/", post(fql_handler))
        .route("/api/v1/schema", get(schema_overview))
        .route("/api/v1/schema/entities/:entity_id", get(schema_entity))
        .with_state(state.clone())
        .layer(middleware::from_fn(auth_middleware))
        .layer(Extension(auth_config))
        .layer(Extension(idempotency_store.clone()))
        .layer(Extension(SchemaState {
            storage: storage.clone(),
            function_registry: function_registry.clone(),
        }))
        .layer(Extension(NlState {
            config: config.nl.clone(),
        }))
        .layer(DefaultBodyLimit::max(1024 * 1024)); // 1MB max request body

    // Public routes (no auth)
    let public = Router::new()
        .route("/health", get(health_handler))
        .route("/ready", get(readiness_handler))
        .with_state(Readiness {
            storage: storage.clone(),
            gate: Arc::default(),
        })
        .route(
            "/metrics",
            get({
                let handle = prom_handle;
                move || std::future::ready(handle.render())
            }),
        );

    let app = public.merge(protected);

    let addr = config.listen_addr();
    tracing::info!("DblEntry HTTP listening on {}", addr);

    if config.grpc.enabled {
        let grpc_addr = format!("{}:{}", config.server.host, config.grpc.port)
            .parse()
            .expect("Invalid gRPC listen address");
        let grpc_service =
            DblEntryService::with_store(state.clone(), storage.clone(), idempotency_store);
        tracing::info!("DblEntry gRPC listening on {}", grpc_addr);

        let grpc_server = tonic::transport::Server::builder()
            .add_service(DblEntryServer::new(grpc_service))
            .serve(grpc_addr);

        let http_server = axum::Server::bind(&addr).serve(app.into_make_service());

        // Run both servers concurrently
        tokio::select! {
            result = http_server => {
                if let Err(e) = result {
                    tracing::error!("HTTP server error: {}", e);
                }
            }
            result = grpc_server => {
                if let Err(e) = result {
                    tracing::error!("gRPC server error: {}", e);
                }
            }
        }
    } else {
        axum::Server::bind(&addr)
            .serve(app.into_make_service())
            .await?;
    }

    Ok(())
}

async fn health_handler() -> Json<HealthResponse> {
    Json(HealthResponse {
        status: "ok",
        version: env!("CARGO_PKG_VERSION"),
    })
}

#[derive(Clone)]
struct Readiness {
    storage: Arc<dyn StorageBackend>,
    gate: Arc<tokio::sync::Mutex<()>>,
}

async fn readiness_handler(State(probe): State<Readiness>) -> impl IntoResponse {
    let check = async move {
        // Timing out a blocking task cannot cancel its database call. Keep
        // the guard in that task so an outage can occupy at most one worker.
        let guard = probe.gate.lock_owned().await;
        tokio::task::spawn_blocking(move || {
            let _guard = guard;
            probe.storage.try_entity_exists(DEFAULT_ENTITY)
        })
        .await
    };
    match tokio::time::timeout(std::time::Duration::from_secs(2), check).await {
        Ok(Ok(Ok(true))) => (StatusCode::OK, health_handler().await),
        _ => (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(HealthResponse {
                status: "unavailable",
                version: env!("CARGO_PKG_VERSION"),
            }),
        ),
    }
}

async fn fql_handler(
    State(exec): State<Arc<StatementExecutor>>,
    query: String,
) -> impl IntoResponse {
    counter!("fql_requests_total", 1);
    let start = std::time::Instant::now();

    let statements = match lexer::parse(&query) {
        Ok(s) => s,
        Err(e) => {
            tracing::warn!("FQL parse error: {}", e);
            counter!("fql_errors_total", 1, "type" => "parse");
            let resp = TextFqlResponse {
                success: false,
                results: vec![],
                error: Some(format!("Parse error: {}", e)),
                metadata: TextFqlMetadata {
                    statements_executed: 0,
                    journals_created: 0,
                },
            };
            return (StatusCode::BAD_REQUEST, Json(resp));
        }
    };

    let eff_date = time::OffsetDateTime::now_utc().date();
    let mut context = ExecutionContext::new(eff_date, QueryVariables::new());

    match exec.execute_script_async(&mut context, statements).await {
        Ok(script_results) => {
            let mut results = Vec::new();
            let mut total_journals = 0usize;
            for result in &script_results {
                total_journals += result.journals_created;
                let result_str = format_execution_result(result);
                if !result_str.trim().is_empty() {
                    results.push(result_str);
                }
            }

            let duration = start.elapsed();
            histogram!("fql_request_duration_seconds", duration.as_secs_f64());
            counter!("fql_statements_total", script_results.len() as u64);
            counter!("fql_journals_created_total", total_journals as u64);

            tracing::debug!(
                statements = script_results.len(),
                journals = total_journals,
                duration_ms = duration.as_millis() as u64,
                "FQL query executed"
            );

            let resp = TextFqlResponse {
                success: true,
                results,
                error: None,
                metadata: TextFqlMetadata {
                    statements_executed: script_results.len(),
                    journals_created: total_journals,
                },
            };
            (StatusCode::OK, Json(resp))
        }
        Err(e) => {
            tracing::error!("FQL execution error: {}", e);
            counter!("fql_errors_total", 1, "type" => "execution");
            let duration = start.elapsed();
            histogram!("fql_request_duration_seconds", duration.as_secs_f64());

            let resp = TextFqlResponse {
                success: false,
                results: vec![],
                error: Some(public_error(&e)),
                metadata: TextFqlMetadata {
                    statements_executed: 0,
                    journals_created: 0,
                },
            };
            (evaluation_status(&e), Json(resp))
        }
    }
}

/// Escape a string value for safe interpolation into FQL single-quoted literals.
/// Doubles any single quotes to prevent FQL injection.
fn escape_fql(s: &str) -> String {
    s.replace('\'', "''")
}

/// Validate that a value contains only safe identifier characters (alphanumeric, underscore, hyphen).
fn is_safe_identifier(s: &str) -> bool {
    !s.is_empty()
        && s.chars()
            .all(|c| c.is_alphanumeric() || c == '_' || c == '-')
}

/// Validate that a string is a safe date literal (YYYY-MM-DD format only).
fn is_safe_date(s: &str) -> bool {
    s.len() == 10
        && s.as_bytes()[4] == b'-'
        && s.as_bytes()[7] == b'-'
        && s.chars().enumerate().all(|(i, c)| {
            if i == 4 || i == 7 {
                c == '-'
            } else {
                c.is_ascii_digit()
            }
        })
}

// --- REST API types ---

#[derive(Deserialize)]
struct CreateAccountRequest {
    id: String,
    account_type: String,
}

#[derive(Deserialize)]
struct CreateRateRequest {
    id: String,
}

#[derive(Deserialize)]
struct SetRateRequest {
    rate: String,
    date: String,
}

#[derive(Deserialize)]
struct CreateJournalRequest {
    date: String,
    amount: String,
    description: String,
    #[serde(default)]
    dimensions: std::collections::HashMap<String, String>,
    operations: Vec<JournalOperationRequest>,
}

#[derive(Deserialize)]
struct JournalOperationRequest {
    #[serde(rename = "type")]
    op_type: String,
    account: String,
    #[serde(default)]
    amount: Option<String>,
}

#[derive(Deserialize)]
struct BalanceQuery {
    date: String,
    #[serde(default)]
    dimension_key: Option<String>,
    #[serde(default)]
    dimension_value: Option<String>,
}

#[derive(Deserialize)]
struct StatementQuery {
    from: String,
    to: String,
    #[serde(default)]
    dimension_key: Option<String>,
    #[serde(default)]
    dimension_value: Option<String>,
}

#[derive(Deserialize)]
struct TrialBalanceQuery {
    date: String,
}

#[derive(Serialize)]
struct RestResponse<T: Serialize> {
    success: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    data: Option<T>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

fn rest_ok<T: Serialize>(data: T) -> (StatusCode, Json<RestResponse<T>>) {
    (
        StatusCode::OK,
        Json(RestResponse {
            success: true,
            data: Some(data),
            error: None,
        }),
    )
}

fn rest_created<T: Serialize>(data: T) -> (StatusCode, Json<RestResponse<T>>) {
    (
        StatusCode::CREATED,
        Json(RestResponse {
            success: true,
            data: Some(data),
            error: None,
        }),
    )
}

fn rest_err<T: Serialize>(status: StatusCode, msg: String) -> (StatusCode, Json<RestResponse<T>>) {
    (
        status,
        Json(RestResponse {
            success: false,
            data: None,
            error: Some(msg),
        }),
    )
}

// --- REST API handlers ---

async fn rest_create_account(
    State(exec): State<Arc<StatementExecutor>>,
    Json(req): Json<CreateAccountRequest>,
) -> impl IntoResponse {
    if !is_safe_identifier(&req.id) {
        return rest_err(
            StatusCode::BAD_REQUEST,
            "Invalid account ID: must be alphanumeric".to_string(),
        );
    }
    if !is_safe_identifier(&req.account_type) {
        return rest_err(StatusCode::BAD_REQUEST, "Invalid account type".to_string());
    }
    let fql = format!(
        "CREATE ACCOUNT @{} {}",
        req.id,
        req.account_type.to_uppercase()
    );
    execute_fql_rest(&exec, &fql).await
}

async fn rest_list_accounts(State(exec): State<Arc<StatementExecutor>>) -> impl IntoResponse {
    let fql = "GET trial_balance(2099-12-31) AS accounts";
    // Use a simple FQL to list - returns the accounts via trial balance
    execute_fql_rest(&exec, fql).await
}

async fn rest_list_entities(
    State(exec): State<Arc<StatementExecutor>>,
) -> Result<Json<Vec<String>>, StatusCode> {
    let entities = tokio::task::spawn_blocking(move || exec.try_list_entities())
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
        .iter()
        .map(|entity| entity.to_string())
        .collect();
    Ok(Json(entities))
}

async fn rest_create_entity(
    State(exec): State<Arc<StatementExecutor>>,
    Json(req): Json<CreateEntityRestRequest>,
) -> impl IntoResponse {
    let fql = format!("CREATE ENTITY '{}'", escape_fql(&req.name));
    execute_fql_rest(&exec, &fql).await
}

async fn rest_create_rate(
    State(exec): State<Arc<StatementExecutor>>,
    Json(req): Json<CreateRateRequest>,
) -> impl IntoResponse {
    if !is_safe_identifier(&req.id) {
        return rest_err(
            StatusCode::BAD_REQUEST,
            "Invalid rate ID: must be alphanumeric".to_string(),
        );
    }
    let fql = format!("CREATE RATE {}", req.id);
    execute_fql_rest(&exec, &fql).await
}

async fn rest_set_rate(
    State(exec): State<Arc<StatementExecutor>>,
    Path(id): Path<String>,
    Json(req): Json<SetRateRequest>,
) -> impl IntoResponse {
    if !is_safe_identifier(&id) {
        return rest_err(StatusCode::BAD_REQUEST, "Invalid rate ID".to_string());
    }
    if !is_safe_identifier(&req.rate) && req.rate.parse::<f64>().is_err() {
        return rest_err(StatusCode::BAD_REQUEST, "Invalid rate value".to_string());
    }
    if !is_safe_date(&req.date) {
        return rest_err(
            StatusCode::BAD_REQUEST,
            "Invalid date format: expected YYYY-MM-DD".to_string(),
        );
    }
    let fql = format!("SET RATE {} {} {}", id, req.rate, req.date);
    execute_fql_rest(&exec, &fql).await
}

async fn rest_create_journal(
    State(exec): State<Arc<StatementExecutor>>,
    Json(req): Json<CreateJournalRequest>,
) -> impl IntoResponse {
    if !is_safe_date(&req.date) {
        return rest_err(
            StatusCode::BAD_REQUEST,
            "Invalid date format: expected YYYY-MM-DD".to_string(),
        );
    }
    if req.amount.parse::<rust_decimal::Decimal>().is_err() {
        return rest_err(StatusCode::BAD_REQUEST, "Invalid amount".to_string());
    }
    for op in &req.operations {
        if !is_safe_identifier(&op.account) {
            return rest_err(
                StatusCode::BAD_REQUEST,
                format!("Invalid account ID: {}", op.account),
            );
        }
        if !is_safe_identifier(&op.op_type) {
            return rest_err(
                StatusCode::BAD_REQUEST,
                format!("Invalid operation type: {}", op.op_type),
            );
        }
    }
    for k in req.dimensions.keys() {
        if !is_safe_identifier(k) {
            return rest_err(
                StatusCode::BAD_REQUEST,
                format!("Invalid dimension key: {}", k),
            );
        }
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

    execute_fql_rest(&exec, &fql).await
}

async fn rest_get_balance(
    State(exec): State<Arc<StatementExecutor>>,
    Path(id): Path<String>,
    Query(params): Query<BalanceQuery>,
) -> impl IntoResponse {
    if !is_safe_identifier(&id) {
        return rest_err(StatusCode::BAD_REQUEST, "Invalid account ID".to_string());
    }
    if !is_safe_date(&params.date) {
        return rest_err(
            StatusCode::BAD_REQUEST,
            "Invalid date format: expected YYYY-MM-DD".to_string(),
        );
    }
    let dim = match (&params.dimension_key, &params.dimension_value) {
        (Some(k), Some(v)) => {
            if !is_safe_identifier(k) {
                return rest_err(StatusCode::BAD_REQUEST, "Invalid dimension key".to_string());
            }
            format!(", {}='{}'", k, escape_fql(v))
        }
        _ => String::new(),
    };
    let fql = format!("GET balance(@{}, {}{}) AS result", id, params.date, dim);
    execute_fql_rest(&exec, &fql).await
}

async fn rest_get_statement(
    State(exec): State<Arc<StatementExecutor>>,
    Path(id): Path<String>,
    Query(params): Query<StatementQuery>,
) -> impl IntoResponse {
    if !is_safe_identifier(&id) {
        return rest_err(StatusCode::BAD_REQUEST, "Invalid account ID".to_string());
    }
    if !is_safe_date(&params.from) || !is_safe_date(&params.to) {
        return rest_err(
            StatusCode::BAD_REQUEST,
            "Invalid date format: expected YYYY-MM-DD".to_string(),
        );
    }
    let dim = match (&params.dimension_key, &params.dimension_value) {
        (Some(k), Some(v)) => {
            if !is_safe_identifier(k) {
                return rest_err(StatusCode::BAD_REQUEST, "Invalid dimension key".to_string());
            }
            format!(", {}='{}'", k, escape_fql(v))
        }
        _ => String::new(),
    };
    let fql = format!(
        "GET statement(@{}, {}, {}{}) AS result",
        id, params.from, params.to, dim
    );
    execute_fql_rest(&exec, &fql).await
}

async fn rest_trial_balance(
    State(exec): State<Arc<StatementExecutor>>,
    Query(params): Query<TrialBalanceQuery>,
) -> impl IntoResponse {
    if !is_safe_date(&params.date) {
        return rest_err(
            StatusCode::BAD_REQUEST,
            "Invalid date format: expected YYYY-MM-DD".to_string(),
        );
    }
    let fql = format!("GET trial_balance({}) AS result", params.date);
    execute_fql_rest(&exec, &fql).await
}

async fn execute_fql_rest(
    exec: &Arc<StatementExecutor>,
    fql: &str,
) -> (StatusCode, Json<RestResponse<String>>) {
    let statements = match lexer::parse(fql) {
        Ok(s) => s,
        Err(e) => {
            return rest_err(
                StatusCode::BAD_REQUEST,
                format!("Internal FQL error: {}", e),
            )
        }
    };

    let eff_date = time::OffsetDateTime::now_utc().date();
    let mut context = ExecutionContext::new(eff_date, QueryVariables::new());
    let mut output = String::new();

    let results = match exec.execute_script_async(&mut context, statements).await {
        Ok(results) => results,
        Err(e) => return rest_err(evaluation_status(&e), public_error(&e)),
    };
    for result in results {
        let s = format_execution_result(&result);
        if !s.trim().is_empty() {
            output.push_str(&s);
        }
    }

    if output.is_empty() {
        rest_created("ok".to_string())
    } else {
        rest_ok(output)
    }
}
