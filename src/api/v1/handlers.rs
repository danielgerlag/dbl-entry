use std::sync::Arc;

use axum::{
    extract::State,
    http::{header, HeaderMap, StatusCode},
    response::IntoResponse,
    Extension, Json,
};
use metrics::{counter, histogram};

use crate::{
    api::{TextFqlMetadata, TextFqlResponse},
    auth::CallerScope,
    display::format_execution_result,
    evaluator::{EvaluationError, QueryVariables},
    idempotency::{IdempotencyStore, Outcome, RequestKey},
    lexer,
    statement_executor::{ExecutionContext, ExecutionResult, StatementExecutor},
};

use super::mappers;

use super::types::{
    BatchFqlRequest, BatchFqlResponse, BatchResultEntry, FqlMetadataDto, ResultEntryDto,
};

fn wants_json(headers: &HeaderMap) -> bool {
    headers
        .get(header::ACCEPT)
        .and_then(|v| v.to_str().ok())
        .map(|v| v.contains("application/json"))
        .unwrap_or(false)
}

fn render(
    results: &[ExecutionResult],
    structured: bool,
) -> Result<serde_json::Value, EvaluationError> {
    if structured {
        serde_json::to_value(mappers::map_execution_results(results))
    } else {
        serde_json::to_value(TextFqlResponse {
            success: true,
            results: results
                .iter()
                .map(format_execution_result)
                .filter(|s| !s.trim().is_empty())
                .collect(),
            error: None,
            metadata: TextFqlMetadata {
                statements_executed: results.len(),
                journals_created: results.iter().map(|r| r.journals_created).sum(),
            },
        })
    }
    .map_err(|e| EvaluationError::Internal(e.to_string()))
}

fn text_error(error: String) -> axum::response::Response {
    Json(TextFqlResponse {
        success: false,
        results: vec![],
        error: Some(error),
        metadata: TextFqlMetadata {
            statements_executed: 0,
            journals_created: 0,
        },
    })
    .into_response()
}

pub async fn fql_handler_v1(
    State(exec): State<Arc<StatementExecutor>>,
    Extension(idempotency): Extension<Arc<IdempotencyStore>>,
    Extension(scope): Extension<CallerScope>,
    headers: HeaderMap,
    query: String,
) -> impl IntoResponse {
    counter!("fql_requests_total", 1);
    let start = std::time::Instant::now();
    let structured = wants_json(&headers);
    let header = match retry_header(&headers) {
        Ok(header) => header,
        Err(response) => return response,
    };
    let request_key = header.map(|(_, key)| RequestKey::new(&scope, key, &query, structured));
    let respond = |status, mut response: axum::response::Response| {
        *response.status_mut() = status;
        if let Some((key, _)) = header {
            response
                .headers_mut()
                .insert("Idempotency-Key", key.clone());
        }
        histogram!(
            "fql_request_duration_seconds",
            start.elapsed().as_secs_f64()
        );
        response
    };

    let statements = match lexer::parse(&query) {
        Ok(s) => s,
        Err(e) => {
            tracing::warn!("FQL parse error: {}", e);
            counter!("fql_errors_total", 1, "type" => "parse");
            return respond(
                StatusCode::BAD_REQUEST,
                if structured {
                    Json(mappers::error_response(mappers::map_parse_error(
                        &e.to_string(),
                    )))
                    .into_response()
                } else {
                    text_error(format!("Parse error: {e}"))
                },
            );
        }
    };

    let result = tokio::task::spawn_blocking(move || {
        let mut context = ExecutionContext::new(
            time::OffsetDateTime::now_utc().date(),
            QueryVariables::new(),
        );
        let mut counts = (0, 0);
        let mut serialize = |results: &[ExecutionResult]| {
            counts = (
                results.len(),
                results.iter().map(|r| r.journals_created).sum::<usize>(),
            );
            render(results, structured)
        };
        let outcome = if let Some(key) = request_key {
            idempotency.execute(&exec, &mut context, &statements, &key, serialize)?
        } else {
            Outcome::New(serialize(&exec.execute_script(&mut context, &statements)?)?)
        };
        if matches!(outcome, Outcome::New(_)) {
            counter!("fql_statements_total", counts.0 as u64);
            counter!("fql_journals_created_total", counts.1 as u64);
        }
        Ok(outcome)
    })
    .await
    .unwrap_or_else(|error| {
        tracing::error!(%error, "Script worker failed");
        Err(EvaluationError::Internal("Script worker failed".into()))
    });
    match result {
        Ok(Outcome::New(body)) => respond(StatusCode::OK, Json(body).into_response()),
        Ok(Outcome::Replay(body)) => {
            respond(StatusCode::ALREADY_REPORTED, Json(body).into_response())
        }
        Ok(other) => {
            let message = if matches!(other, Outcome::Busy) {
                "Request with this idempotency key is already in progress"
            } else {
                "Idempotency key already used with a different request"
            };
            respond(
                StatusCode::CONFLICT,
                Json(serde_json::json!({"success":false,"error":message})).into_response(),
            )
        }
        Err(e) => {
            tracing::error!("FQL execution error: {}", e);
            counter!("fql_errors_total", 1, "type" => "execution");
            respond(
                crate::api::evaluation_status(&e),
                if structured {
                    Json(mappers::error_response(mappers::map_evaluation_error(&e))).into_response()
                } else {
                    text_error(crate::api::public_error(&e))
                },
            )
        }
    }
}

#[allow(clippy::result_large_err)]
fn retry_header(
    headers: &HeaderMap,
) -> Result<Option<(&axum::http::HeaderValue, &str)>, axum::response::Response> {
    let mut values = headers.get_all("Idempotency-Key").iter();
    let Some(value) = values.next() else {
        return Ok(None);
    };
    if let Ok(key) = value.to_str() {
        if !key.trim().is_empty() && values.next().is_none() {
            return Ok(Some((value, key)));
        }
    }
    Err((
        StatusCode::BAD_REQUEST,
        Json(serde_json::json!({"success":false,"error":"Expected one non-empty Idempotency-Key"})),
    )
        .into_response())
}

fn batch_error(status: StatusCode, error: String) -> axum::response::Response {
    (
        status,
        Json(BatchFqlResponse {
            success: false,
            results: vec![],
            error: Some(error),
            metadata: FqlMetadataDto {
                statements_executed: 0,
                journals_created: 0,
            },
        }),
    )
        .into_response()
}

pub async fn batch_fql_handler(
    State(exec): State<Arc<StatementExecutor>>,
    Extension(store): Extension<Arc<IdempotencyStore>>,
    Extension(scope): Extension<CallerScope>,
    headers: HeaderMap,
    Json(req): Json<BatchFqlRequest>,
) -> axum::response::Response {
    counter!("fql_requests_total", 1);
    let start = std::time::Instant::now();
    let header = match retry_header(&headers) {
        Ok(h) => h,
        Err(r) => return r,
    };
    if req.statements.len() > 100 {
        return batch_error(
            StatusCode::BAD_REQUEST,
            "Batch size exceeds maximum of 100 statements".into(),
        );
    }
    let key = header.map(|(_, key)| {
        RequestKey::tagged(
            &scope,
            key,
            &serde_json::to_string(&req).expect("batch contains only strings and booleans"),
            2,
        )
    });
    let result = tokio::task::spawn_blocking(move || execute_batch(&exec, &store, key, req))
        .await
        .unwrap_or_else(|_| {
            Err(BatchError::Execution(EvaluationError::Internal(
                "Batch worker failed".into(),
            )))
        });
    histogram!(
        "fql_request_duration_seconds",
        start.elapsed().as_secs_f64()
    );
    let mut response = match result {
        Ok(Outcome::New(body)) => Json(body).into_response(),
        Ok(Outcome::Replay(body)) => (StatusCode::ALREADY_REPORTED, Json(body)).into_response(),
        Ok(Outcome::Conflict) => batch_error(
            StatusCode::CONFLICT,
            "Idempotency key already used with a different request".into(),
        ),
        Ok(Outcome::Busy) => {
            batch_error(StatusCode::CONFLICT, "Request already in progress".into())
        }
        Err(BatchError::Parse(id, error)) => {
            let body = BatchFqlResponse {
                success: false,
                error: Some(error.clone()),
                results: vec![BatchResultEntry {
                    id,
                    success: false,
                    status: Some(400),
                    data: vec![],
                    error: Some(error),
                }],
                metadata: FqlMetadataDto {
                    statements_executed: 0,
                    journals_created: 0,
                },
            };
            (StatusCode::BAD_REQUEST, Json(body)).into_response()
        }
        Err(BatchError::Execution(e)) => {
            counter!("fql_errors_total", 1, "type" => "batch");
            batch_error(
                crate::api::evaluation_status(&e),
                crate::api::public_error(&e),
            )
        }
    };
    if let Some((value, _)) = header {
        response
            .headers_mut()
            .insert("Idempotency-Key", value.clone());
    }
    response
}

enum BatchError {
    Parse(String, String),
    Execution(EvaluationError),
}

impl From<EvaluationError> for BatchError {
    fn from(e: EvaluationError) -> Self {
        Self::Execution(e)
    }
}

type Entry = (String, Result<Vec<crate::ast::Statement>, String>);

fn execute_batch(
    exec: &StatementExecutor,
    store: &IdempotencyStore,
    key: Option<RequestKey>,
    req: BatchFqlRequest,
) -> Result<Outcome, BatchError> {
    let mut ctx = ExecutionContext::new(
        time::OffsetDateTime::now_utc().date(),
        QueryVariables::new(),
    );
    let mut entries = Vec::new();
    let mut plan = Vec::new();
    let mut count = 0;
    for entry in req.statements {
        let parsed = lexer::parse(&entry.fql)
            .map_err(|e| format!("Parse error in statement '{}': {e}", entry.id));
        match &parsed {
            Err(e) if req.transaction => return Err(BatchError::Parse(entry.id, e.clone())),
            Ok(stmts) => {
                count += stmts.len();
                if (req.transaction || key.is_some()) && count > 1000 {
                    return Err(EvaluationError::InvalidArgument(
                        "Batch exceeds maximum of 1000 statements".into(),
                    )
                    .into());
                }
                // Independent entries reset their entity, including in the outer
                // writer-lock plan. The plan is never executed for partial batches.
                if !req.transaction && key.is_some() {
                    plan.push(crate::ast::Statement::UseEntity(
                        crate::storage::DEFAULT_ENTITY.into(),
                    ));
                }
                if req.transaction || key.is_some() {
                    plan.extend_from_slice(stmts);
                }
            }
            _ => {}
        }
        entries.push((entry.id, parsed));
    }
    let keyed = key.is_some();
    let run = |ctx: &mut ExecutionContext| {
        let mut body = BatchFqlResponse {
            success: true,
            results: Vec::new(),
            error: None,
            metadata: FqlMetadataDto {
                statements_executed: 0,
                journals_created: 0,
            },
        };
        if req.transaction {
            let results = if keyed {
                exec.run_statements(ctx, &plan)?
            } else {
                exec.execute_script(ctx, &plan)?
            };
            let mut rest = results.as_slice();
            for (id, parsed) in entries {
                let (group, tail) = rest.split_at(parsed.expect("validated").len());
                push_results(&mut body, id, group);
                rest = tail;
            }
        } else {
            partial_batch(exec, ctx, entries, keyed, &mut body)?;
        }
        serde_json::to_value(body).map_err(|e| EvaluationError::Internal(e.to_string()))
    };
    let outcome = if let Some(key) = key {
        store.execute_operation(exec, &mut ctx, &plan, &key, run)?
    } else {
        Outcome::New(run(&mut ctx)?)
    };
    if let Outcome::New(body) = &outcome {
        counter!(
            "fql_statements_total",
            body["metadata"]["statements_executed"]
                .as_u64()
                .unwrap_or_default()
        );
        counter!(
            "fql_journals_created_total",
            body["metadata"]["journals_created"]
                .as_u64()
                .unwrap_or_default()
        );
    }
    Ok(outcome)
}

fn partial_batch(
    exec: &StatementExecutor,
    ctx: &mut ExecutionContext,
    entries: Vec<Entry>,
    keyed: bool,
    body: &mut BatchFqlResponse,
) -> Result<(), EvaluationError> {
    for (id, parsed) in entries {
        let mut child = ExecutionContext::new(ctx.effective_date, ctx.variables.clone());
        let result = parsed
            .map_err(EvaluationError::InvalidArgument)
            .and_then(|stmts| {
                if keyed {
                    // Separate savepoints preserve successful entries. Their receipt
                    // and writes must survive a disconnect or a restart together.
                    exec.run_batch_entry(&mut child, &stmts)
                } else {
                    exec.execute_script(&mut child, &stmts)
                }
            });
        match result {
            Ok(results) => {
                ctx.variables = child.variables;
                push_results(body, id, &results);
            }
            Err(e) => {
                let status = crate::api::evaluation_status(&e);
                if keyed && status.is_server_error() {
                    return Err(e);
                }
                body.success = false;
                body.results.push(BatchResultEntry {
                    id,
                    success: false,
                    status: Some(status.as_u16()),
                    data: vec![],
                    error: Some(crate::api::public_error(&e)),
                });
            }
        }
    }
    Ok(())
}

fn push_results(body: &mut BatchFqlResponse, id: String, results: &[ExecutionResult]) {
    let mut data = Vec::new();
    for r in results {
        body.metadata.journals_created += r.journals_created;
        data.extend(r.variables.iter().map(|(name, value)| ResultEntryDto {
            name: name.to_string(),
            value: mappers::map_data_value(value),
        }));
    }
    body.metadata.statements_executed += results.len();
    body.results.push(BatchResultEntry {
        id,
        success: true,
        status: None,
        data,
        error: None,
    });
}
