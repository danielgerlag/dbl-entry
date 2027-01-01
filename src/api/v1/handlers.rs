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
    .map_err(|e| EvaluationError::General(e.to_string()))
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
    let mut keys = headers.get_all("Idempotency-Key").iter();
    let header = keys.next();
    let request_key = if let Some(value) = header {
        let Some(key) = value
            .to_str()
            .ok()
            .filter(|k| !k.trim().is_empty() && keys.next().is_none())
        else {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({
                    "success": false,
                    "error": "Expected one non-empty Idempotency-Key"
                })),
            )
                .into_response();
        };
        Some(RequestKey::new(&scope, key, &query, structured))
    } else {
        None
    };
    let respond = |status, mut response: axum::response::Response| {
        *response.status_mut() = status;
        if let Some(key) = header {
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
        Err(EvaluationError::General("Script worker failed".into()))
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
                StatusCode::INTERNAL_SERVER_ERROR,
                if structured {
                    Json(mappers::error_response(mappers::map_evaluation_error(&e))).into_response()
                } else {
                    text_error(e.to_string())
                },
            )
        }
    }
}

pub async fn batch_fql_handler(
    State(exec): State<Arc<StatementExecutor>>,
    Json(req): Json<BatchFqlRequest>,
) -> impl IntoResponse {
    counter!("fql_requests_total", 1);
    let start = std::time::Instant::now();

    if req.statements.len() > 100 {
        return (
            StatusCode::BAD_REQUEST,
            Json(BatchFqlResponse {
                success: false,
                results: vec![],
                error: Some("Batch size exceeds maximum of 100 statements".to_string()),
                metadata: FqlMetadataDto {
                    statements_executed: 0,
                    journals_created: 0,
                },
            }),
        );
    }

    let eff_date = time::OffsetDateTime::now_utc().date();
    let mut context = ExecutionContext::new(eff_date, QueryVariables::new());
    let mut results = Vec::new();
    let mut total_journals = 0usize;
    let mut total_statements = 0usize;
    let mut all_success = true;

    if req.transaction {
        // Transactional mode: parse all first, then execute as one script
        let mut parsed_batches: Vec<(String, Vec<crate::ast::Statement>)> = Vec::new();
        for entry in &req.statements {
            match lexer::parse(&entry.fql) {
                Ok(stmts) => parsed_batches.push((entry.id.clone(), stmts)),
                Err(e) => {
                    return (
                        StatusCode::BAD_REQUEST,
                        Json(BatchFqlResponse {
                            success: false,
                            results: vec![BatchResultEntry {
                                id: entry.id.clone(),
                                success: false,
                                data: vec![],
                                error: Some(format!("Parse error: {}", e)),
                            }],
                            error: Some(format!("Parse error in statement '{}': {}", entry.id, e)),
                            metadata: FqlMetadataDto {
                                statements_executed: 0,
                                journals_created: 0,
                            },
                        }),
                    );
                }
            }
        }

        let mut all_stmts = Vec::new();
        let mut stmt_boundaries: Vec<(String, usize, usize)> = Vec::new();
        for (id, stmts) in &parsed_batches {
            let start_idx = all_stmts.len();
            let count = stmts.len();
            all_stmts.extend(stmts.iter().cloned());
            stmt_boundaries.push((id.clone(), start_idx, count));
        }

        if all_stmts.len() > 1000 {
            return (
                StatusCode::BAD_REQUEST,
                Json(BatchFqlResponse {
                    success: false,
                    results: vec![],
                    error: Some(format!(
                        "Total statement count ({}) exceeds maximum of 1000",
                        all_stmts.len()
                    )),
                    metadata: FqlMetadataDto {
                        statements_executed: 0,
                        journals_created: 0,
                    },
                }),
            );
        }

        match exec.execute_script_async(&mut context, all_stmts).await {
            Ok(script_results) => {
                let mut result_idx = 0;
                for (id, _, count) in &stmt_boundaries {
                    let mut entry_data = Vec::new();
                    let mut entry_journals = 0;
                    for _ in 0..*count {
                        if result_idx < script_results.len() {
                            let r = &script_results[result_idx];
                            entry_journals += r.journals_created;
                            for (name, value) in &r.variables {
                                entry_data.push(ResultEntryDto {
                                    name: name.to_string(),
                                    value: mappers::map_data_value(value),
                                });
                            }
                            result_idx += 1;
                        }
                    }
                    total_journals += entry_journals;
                    total_statements += *count;
                    results.push(BatchResultEntry {
                        id: id.clone(),
                        success: true,
                        data: entry_data,
                        error: None,
                    });
                }
            }
            Err(e) => {
                let duration = start.elapsed();
                histogram!("fql_request_duration_seconds", duration.as_secs_f64());
                counter!("fql_errors_total", 1, "type" => "execution");
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(BatchFqlResponse {
                        success: false,
                        results: vec![],
                        error: Some(format!("{}", e)),
                        metadata: FqlMetadataDto {
                            statements_executed: 0,
                            journals_created: 0,
                        },
                    }),
                );
            }
        }
    } else {
        // Non-transactional mode: execute each entry independently
        for entry in &req.statements {
            match lexer::parse(&entry.fql) {
                Ok(stmts) => {
                    let mut entry_context =
                        ExecutionContext::new(eff_date, context.variables.clone());
                    match exec.execute_script_async(&mut entry_context, stmts).await {
                        Ok(script_results) => {
                            let mut entry_data = Vec::new();
                            let mut entry_journals = 0;
                            for r in &script_results {
                                entry_journals += r.journals_created;
                                for (name, value) in &r.variables {
                                    entry_data.push(ResultEntryDto {
                                        name: name.to_string(),
                                        value: mappers::map_data_value(value),
                                    });
                                }
                            }
                            total_journals += entry_journals;
                            total_statements += script_results.len();
                            context.variables.extend(entry_context.variables);
                            results.push(BatchResultEntry {
                                id: entry.id.clone(),
                                success: true,
                                data: entry_data,
                                error: None,
                            });
                        }
                        Err(e) => {
                            all_success = false;
                            results.push(BatchResultEntry {
                                id: entry.id.clone(),
                                success: false,
                                data: vec![],
                                error: Some(format!("{}", e)),
                            });
                        }
                    }
                }
                Err(e) => {
                    all_success = false;
                    results.push(BatchResultEntry {
                        id: entry.id.clone(),
                        success: false,
                        data: vec![],
                        error: Some(format!("Parse error: {}", e)),
                    });
                }
            }
        }
    }

    let duration = start.elapsed();
    histogram!("fql_request_duration_seconds", duration.as_secs_f64());
    counter!("fql_statements_total", total_statements as u64);
    counter!("fql_journals_created_total", total_journals as u64);

    (
        StatusCode::OK,
        Json(BatchFqlResponse {
            success: all_success,
            results,
            error: None,
            metadata: FqlMetadataDto {
                statements_executed: total_statements,
                journals_created: total_journals,
            },
        }),
    )
}
