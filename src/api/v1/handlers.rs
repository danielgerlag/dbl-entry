use std::sync::Arc;

use axum::{
    extract::State,
    http::{header, HeaderMap, StatusCode},
    response::IntoResponse,
    Json,
};
use metrics::{counter, histogram};

use crate::{
    api::{TextFqlMetadata, TextFqlResponse},
    display::format_execution_result,
    evaluator::{EvaluationError, QueryVariables},
    lexer,
    statement_executor::{ExecutionContext, ExecutionResult, StatementExecutor},
    storage::{current_time_ms, IdempotencyClaim, StorageError},
};

use super::mappers;

use super::types::{
    BatchFqlRequest, BatchFqlResponse, BatchResultEntry, FqlMetadataDto, ResultEntryDto,
};

/// Lease duration for an in-flight idempotency key claim (30 seconds).
const IDEMPOTENCY_LEASE_MS: u64 = 30_000;
/// Retention TTL for completed idempotency records (24 hours).
const IDEMPOTENCY_TTL_MS: u64 = 86_400_000;

fn wants_json(headers: &HeaderMap) -> bool {
    headers
        .get(header::ACCEPT)
        .and_then(|v| v.to_str().ok())
        .map(|v| v.contains("application/json"))
        .unwrap_or(false)
}

fn set_idempotency_header(response: &mut axum::response::Response, key: &str) {
    if let Ok(val) = key.parse() {
        response.headers_mut().insert("Idempotency-Key", val);
    }
}

fn build_success_json(script_results: &[ExecutionResult], json_mode: bool) -> serde_json::Value {
    if json_mode {
        let resp = mappers::map_execution_results(script_results);
        serde_json::to_value(&resp).unwrap()
    } else {
        let total_journals: usize = script_results.iter().map(|r| r.journals_created).sum();
        let mut results = Vec::new();
        for result in script_results {
            let result_str = format_execution_result(result);
            if !result_str.trim().is_empty() {
                results.push(result_str);
            }
        }
        let resp = TextFqlResponse {
            success: true,
            results,
            error: None,
            metadata: TextFqlMetadata {
                statements_executed: script_results.len(),
                journals_created: total_journals,
            },
        };
        serde_json::to_value(&resp).unwrap()
    }
}

pub async fn fql_handler_v1(
    State(exec): State<Arc<StatementExecutor>>,
    headers: HeaderMap,
    query: String,
) -> impl IntoResponse {
    counter!("fql_requests_total", 1);
    let start = std::time::Instant::now();
    let json_mode = wants_json(&headers);

    let idempotency_key = headers
        .get("Idempotency-Key")
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_string());

    // Phase 1 (DB tx 1): check cache or claim lease with a fresh fencing token.
    let claimed = if let Some(ref key) = idempotency_key {
        let now_ms = current_time_ms();
        match exec.storage().claim_idempotency_key(
            key,
            IDEMPOTENCY_LEASE_MS,
            IDEMPOTENCY_TTL_MS,
            now_ms,
        ) {
            Ok(IdempotencyClaim::Cached { response_body, .. }) => {
                let cached_value: serde_json::Value = serde_json::from_str(&response_body)
                    .unwrap_or(serde_json::Value::String(response_body));
                let mut response = (
                    StatusCode::from_u16(208).unwrap_or(StatusCode::OK),
                    Json(cached_value),
                )
                    .into_response();
                set_idempotency_header(&mut response, key);
                return response;
            }
            Ok(IdempotencyClaim::InFlight) => {
                return (
                    StatusCode::CONFLICT,
                    Json(serde_json::json!({
                        "success": false,
                        "error": "Request with this idempotency key is already in progress"
                    })),
                )
                    .into_response();
            }
            Ok(IdempotencyClaim::Claimed { token }) => Some((key.clone(), token)),
            Err(e) => {
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(serde_json::json!({
                        "success": false,
                        "error": format!("Idempotency storage error: {}", e)
                    })),
                )
                    .into_response();
            }
        }
    } else {
        None
    };

    let statements = match lexer::parse(&query) {
        Ok(s) => s,
        Err(e) => {
            tracing::warn!("FQL parse error: {}", e);
            counter!("fql_errors_total", 1, "type" => "parse");
            let duration = start.elapsed();
            histogram!("fql_request_duration_seconds", duration.as_secs_f64());

            let json_value = if json_mode {
                let resp = mappers::error_response(mappers::map_parse_error(&format!("{}", e)));
                serde_json::to_value(&resp).unwrap()
            } else {
                let resp = TextFqlResponse {
                    success: false,
                    results: vec![],
                    error: Some(format!("Parse error: {}", e)),
                    metadata: TextFqlMetadata {
                        statements_executed: 0,
                        journals_created: 0,
                    },
                };
                serde_json::to_value(&resp).unwrap()
            };

            // Finalize key for BOTH JSON and non-JSON paths so keys are never stranded.
            if let Some((ref key, token)) = claimed {
                let body = serde_json::to_string(&json_value).unwrap_or_default();
                if let Err(StorageError::StaleFencingToken(_)) = exec
                    .storage()
                    .complete_idempotency_key(key, token, &body, 400, current_time_ms())
                {
                    return (
                        StatusCode::CONFLICT,
                        Json(serde_json::json!({
                            "success": false,
                            "error": "Idempotency lease expired and was reclaimed by another request"
                        })),
                    )
                        .into_response();
                }
            }

            let mut response = (StatusCode::BAD_REQUEST, Json(json_value)).into_response();
            if let Some(ref key) = idempotency_key {
                set_idempotency_header(&mut response, key);
            }
            return response;
        }
    };

    let eff_date = time::OffsetDateTime::now_utc().date();
    let mut context = ExecutionContext::new(eff_date, QueryVariables::new());

    // Phase 2 (DB tx 2): execute script + finalize idempotency key atomically.
    let exec_outcome: Result<(Vec<ExecutionResult>, serde_json::Value), EvaluationError> =
        if let Some((ref key, token)) = claimed {
            exec.execute_script_fenced(
                &mut context,
                &statements,
                key,
                token,
                current_time_ms(),
                |script_results| {
                    let val = build_success_json(script_results, json_mode);
                    (serde_json::to_string(&val).unwrap_or_default(), 200)
                },
            )
            .map(|(results, body, _)| {
                let val = serde_json::from_str(&body).unwrap_or(serde_json::Value::Null);
                (results, val)
            })
        } else {
            exec.execute_script(&mut context, &statements)
                .map(|results| {
                    let val = build_success_json(&results, json_mode);
                    (results, val)
                })
        };

    match exec_outcome {
        Ok((script_results, json_value)) => {
            let duration = start.elapsed();
            histogram!("fql_request_duration_seconds", duration.as_secs_f64());

            let total_journals: usize = script_results.iter().map(|r| r.journals_created).sum();
            counter!("fql_statements_total", script_results.len() as u64);
            counter!("fql_journals_created_total", total_journals as u64);

            tracing::debug!(
                statements = script_results.len(),
                journals = total_journals,
                duration_ms = duration.as_millis() as u64,
                "FQL query executed"
            );

            let mut response = (StatusCode::OK, Json(json_value)).into_response();
            if let Some(ref key) = idempotency_key {
                set_idempotency_header(&mut response, key);
            }
            response
        }
        Err(EvaluationError::StorageError(StorageError::StaleFencingToken(_))) => (
            StatusCode::CONFLICT,
            Json(serde_json::json!({
                "success": false,
                "error": "Idempotency lease expired and was reclaimed by another request"
            })),
        )
            .into_response(),
        Err(e) => {
            tracing::error!("FQL execution error: {}", e);
            counter!("fql_errors_total", 1, "type" => "execution");
            let duration = start.elapsed();
            histogram!("fql_request_duration_seconds", duration.as_secs_f64());

            let json_value = if json_mode {
                let resp = mappers::error_response(mappers::map_evaluation_error(&e));
                serde_json::to_value(&resp).unwrap()
            } else {
                let resp = TextFqlResponse {
                    success: false,
                    results: vec![],
                    error: Some(format!("{}", e)),
                    metadata: TextFqlMetadata {
                        statements_executed: 0,
                        journals_created: 0,
                    },
                };
                serde_json::to_value(&resp).unwrap()
            };

            if let Some((ref key, token)) = claimed {
                let body = serde_json::to_string(&json_value).unwrap_or_default();
                let _ = exec.storage().complete_idempotency_key(
                    key,
                    token,
                    &body,
                    500,
                    current_time_ms(),
                );
            }

            let mut response =
                (StatusCode::INTERNAL_SERVER_ERROR, Json(json_value)).into_response();
            if let Some(ref key) = idempotency_key {
                set_idempotency_header(&mut response, key);
            }
            response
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

        match exec.execute_script(&mut context, &all_stmts) {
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
                    match exec.execute_script(&mut entry_context, &stmts) {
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
