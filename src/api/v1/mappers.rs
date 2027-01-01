use dblentry_core::models::{AccountType, DataValue, LotItem, StatementTxn, TrialBalanceItem};
use dblentry_core::storage::StorageError;

use crate::display::format_data_value;
use crate::evaluator::EvaluationError;
use crate::statement_executor::ExecutionResult;

use super::types::*;

pub fn map_execution_results(results: &[ExecutionResult]) -> FqlResponseV1 {
    let mut entries = Vec::new();
    let mut total_journals = 0usize;

    for result in results {
        total_journals += result.journals_created;
        for (name, value) in &result.variables {
            entries.push(ResultEntryDto {
                name: name.to_string(),
                value: map_data_value(value),
            });
        }
    }

    FqlResponseV1 {
        success: true,
        results: entries,
        error: None,
        metadata: FqlMetadataDto {
            statements_executed: results.len(),
            journals_created: total_journals,
        },
    }
}

pub fn map_data_value(value: &DataValue) -> DataValueDto {
    match value {
        DataValue::Null => DataValueDto::Null,
        DataValue::Bool(b) => DataValueDto::Bool(*b),
        DataValue::Int(i) => DataValueDto::Int(*i),
        DataValue::Money(d) => DataValueDto::Money(d.to_string()),
        DataValue::Percentage(d) => DataValueDto::Percentage(d.to_string()),
        DataValue::String(s) => DataValueDto::String(s.to_string()),
        DataValue::Date(d) => DataValueDto::Date(d.to_string()),
        DataValue::AccountId(id) => DataValueDto::AccountId(id.to_string()),
        DataValue::Dimension((key, val)) => DataValueDto::Dimension(DimensionDto {
            key: key.to_string(),
            value: Box::new(map_data_value(val)),
        }),
        DataValue::List(items) => DataValueDto::List(items.iter().map(map_data_value).collect()),
        DataValue::Map(map) => DataValueDto::Map(
            map.iter()
                .map(|(k, v)| MapEntryDto {
                    key: k.to_string(),
                    value: map_data_value(v),
                })
                .collect(),
        ),
        DataValue::Statement(txns) => {
            DataValueDto::Statement(txns.iter().map(map_statement_txn).collect())
        }
        DataValue::TrialBalance(items) => {
            DataValueDto::TrialBalance(items.iter().map(map_trial_balance_item).collect())
        }
        DataValue::Lots(lots) => DataValueDto::Lots(lots.iter().map(map_lot_item).collect()),
    }
}

fn map_trial_balance_item(item: &TrialBalanceItem) -> TrialBalanceItemDto {
    let (debit, credit) = match item.account_type {
        AccountType::Asset | AccountType::Expense => (Some(item.balance.to_string()), None),
        AccountType::Liability | AccountType::Equity | AccountType::Income => {
            (None, Some(item.balance.to_string()))
        }
    };

    TrialBalanceItemDto {
        is_net_income: item.is_net_income,
        account_id: item.account_id.to_string(),
        account_type: serde_json::to_value(&item.account_type)
            .ok()
            .and_then(|v| v.as_str().map(|s| s.to_string()))
            .unwrap_or_default(),
        balance: item.balance.to_string(),
        debit,
        credit,
    }
}

fn map_statement_txn(txn: &StatementTxn) -> StatementTxnDto {
    StatementTxnDto {
        journal_id: txn.journal_id.to_string(),
        date: txn.date.to_string(),
        description: txn.description.to_string(),
        amount: txn.amount.to_string(),
        balance: txn.balance.to_string(),
    }
}

fn map_lot_item(lot: &LotItem) -> LotItemDto {
    LotItemDto {
        date: lot.date.to_string(),
        units: lot.units.to_string(),
        cost_per_unit: lot.cost_per_unit.to_string(),
        total_cost: lot.total_cost.to_string(),
        dimension_values: lot
            .dimensions
            .iter()
            .map(|(k, v)| (k.to_string(), map_data_value(v)))
            .collect(),
        dimensions: lot
            .dimensions
            .iter()
            .map(|(k, v)| (k.to_string(), format_data_value(v)))
            .collect(),
    }
}

pub fn error_response(error: ApiErrorDto) -> FqlResponseV1 {
    FqlResponseV1 {
        success: false,
        results: vec![],
        error: Some(error),
        metadata: FqlMetadataDto {
            statements_executed: 0,
            journals_created: 0,
        },
    }
}

pub fn map_evaluation_error(e: &EvaluationError) -> ApiErrorDto {
    match e {
        EvaluationError::DivideByZero => ApiErrorDto {
            code: "DIVIDE_BY_ZERO".to_string(),
            message: e.to_string(),
            details: None,
        },
        EvaluationError::InvalidType => ApiErrorDto {
            code: "TYPE_ERROR".to_string(),
            message: e.to_string(),
            details: None,
        },
        EvaluationError::UnknownIdentifier(_) => ApiErrorDto {
            code: "UNKNOWN_IDENTIFIER".to_string(),
            message: e.to_string(),
            details: Some(ApiErrorDetails {
                line: None,
                column: None,
                suggestion: None,
            }),
        },
        EvaluationError::UnknownFunction(name) => {
            let known = vec![
                "balance",
                "statement",
                "trial_balance",
                "income_statement",
                "account_count",
                "convert",
                "fx_rate",
                "round",
                "abs",
                "min",
                "max",
                "units",
                "market_value",
                "unrealized_gain",
                "cost_basis",
                "lots",
            ];
            let suggestion = find_closest_match(name, &known);
            ApiErrorDto {
                code: "UNKNOWN_FUNCTION".to_string(),
                message: e.to_string(),
                details: Some(ApiErrorDetails {
                    line: None,
                    column: None,
                    suggestion,
                }),
            }
        }
        EvaluationError::InvalidArgument(_) => ApiErrorDto {
            code: "INVALID_ARGUMENT".to_string(),
            message: e.to_string(),
            details: None,
        },
        EvaluationError::InvalidArgumentCount(_) => ApiErrorDto {
            code: "INVALID_ARGUMENT_COUNT".to_string(),
            message: e.to_string(),
            details: None,
        },
        EvaluationError::StorageError(se) => map_storage_error(se),
        EvaluationError::NoRateFound => ApiErrorDto {
            code: "NO_RATE_FOUND".to_string(),
            message: e.to_string(),
            details: None,
        },
        EvaluationError::Internal(_) => ApiErrorDto {
            code: "INTERNAL_ERROR".into(),
            message: "Internal execution error".into(),
            details: None,
        },
        EvaluationError::General(msg) => ApiErrorDto {
            code: "GENERAL_ERROR".to_string(),
            message: msg.clone(),
            details: None,
        },
    }
}

pub fn map_storage_error(e: &StorageError) -> ApiErrorDto {
    match e {
        StorageError::AmountPrecision => ApiErrorDto {
            code: "AMOUNT_PRECISION".into(),
            message: e.to_string(),
            details: None,
        },
        StorageError::UnbalancedJournal(_) => ApiErrorDto {
            code: "UNBALANCED_JOURNAL".to_string(),
            message: e.to_string(),
            details: None,
        },
        StorageError::AccountNotFound(_) => ApiErrorDto {
            code: "ACCOUNT_NOT_FOUND".to_string(),
            message: e.to_string(),
            details: None,
        },
        StorageError::RateNotFound(_) => ApiErrorDto {
            code: "RATE_NOT_FOUND".to_string(),
            message: e.to_string(),
            details: None,
        },
        StorageError::EntityNotFound(_) => ApiErrorDto {
            code: "ENTITY_NOT_FOUND".to_string(),
            message: e.to_string(),
            details: None,
        },
        StorageError::EntityAlreadyExists(_) => ApiErrorDto {
            code: "ENTITY_ALREADY_EXISTS".to_string(),
            message: e.to_string(),
            details: None,
        },
        StorageError::NoActiveTransaction => ApiErrorDto {
            code: "TRANSACTION_ERROR".to_string(),
            message: e.to_string(),
            details: None,
        },
        StorageError::NoRateFound => ApiErrorDto {
            code: "NO_RATE_FOUND".to_string(),
            message: e.to_string(),
            details: None,
        },
        StorageError::DuplicateAccount(_) => ApiErrorDto {
            code: "ACCOUNT_ALREADY_EXISTS".into(),
            message: e.to_string(),
            details: None,
        },
        StorageError::IOError(_) | StorageError::DatabaseError(_) => ApiErrorDto {
            code: "STORAGE_ERROR".to_string(),
            message: "Internal storage error".to_string(),
            details: None,
        },
        _ => ApiErrorDto {
            code: "STORAGE_ERROR".to_string(),
            message: e.to_string(),
            details: None,
        },
    }
}

pub fn map_parse_error(error_str: &str) -> ApiErrorDto {
    let mut line = None;
    let mut column = None;
    if let Some(pos) = error_str.find("at line ") {
        let rest = &error_str[pos + 8..];
        if let Some(comma) = rest.find(',') {
            line = rest[..comma].trim().parse().ok();
            if let Some(col_pos) = rest.find("column ") {
                let col_rest = &rest[col_pos + 7..];
                column = col_rest
                    .trim_end_matches(|c: char| !c.is_ascii_digit())
                    .parse()
                    .ok();
            }
        }
    }
    ApiErrorDto {
        code: "PARSE_ERROR".to_string(),
        message: format!("Parse error: {}", error_str),
        details: if line.is_some() || column.is_some() {
            Some(ApiErrorDetails {
                line,
                column,
                suggestion: None,
            })
        } else {
            None
        },
    }
}

pub(crate) fn levenshtein(a: &str, b: &str) -> usize {
    let a_bytes = a.as_bytes();
    let b_bytes = b.as_bytes();
    let a_len = a_bytes.len();
    let b_len = b_bytes.len();
    let mut prev = (0..=b_len).collect::<Vec<_>>();
    let mut curr = vec![0; b_len + 1];
    for i in 1..=a_len {
        curr[0] = i;
        for j in 1..=b_len {
            let cost = if a_bytes[i - 1] == b_bytes[j - 1] {
                0
            } else {
                1
            };
            curr[j] = (prev[j] + 1).min(curr[j - 1] + 1).min(prev[j - 1] + cost);
        }
        std::mem::swap(&mut prev, &mut curr);
    }
    prev[b_len]
}

pub(crate) fn find_closest_match(input: &str, candidates: &[&str]) -> Option<String> {
    let input_lower = input.to_lowercase();
    candidates
        .iter()
        .map(|c| (c, levenshtein(&input_lower, &c.to_lowercase())))
        .filter(|(_, d)| *d <= 3)
        .min_by_key(|(_, d)| *d)
        .map(|(c, _)| format!("Did you mean '{}'?", c))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::evaluator::EvaluationError;
    use dblentry_core::storage::StorageError;

    #[test]
    fn test_map_parse_error_with_location() {
        let err = map_parse_error("expected statement at line 3, column 5");
        assert_eq!(err.code, "PARSE_ERROR");
        assert!(err.message.contains("Parse error"));
        let details = err.details.unwrap();
        assert_eq!(details.line, Some(3));
        assert_eq!(details.column, Some(5));
    }

    #[test]
    fn test_map_parse_error_without_location() {
        let err = map_parse_error("unexpected end of input");
        assert_eq!(err.code, "PARSE_ERROR");
        assert!(err.details.is_none());
    }

    #[test]
    fn test_map_evaluation_error_unknown_function_suggestion() {
        let err = map_evaluation_error(&EvaluationError::UnknownFunction("balnce".to_string()));
        assert_eq!(err.code, "UNKNOWN_FUNCTION");
        let details = err.details.unwrap();
        assert!(details.suggestion.is_some());
        assert!(details.suggestion.unwrap().contains("balance"));
    }

    #[test]
    fn test_map_evaluation_error_unknown_function_no_suggestion() {
        let err = map_evaluation_error(&EvaluationError::UnknownFunction("zzzzzzz".to_string()));
        assert_eq!(err.code, "UNKNOWN_FUNCTION");
        let details = err.details.unwrap();
        assert!(details.suggestion.is_none());
    }

    #[test]
    fn test_map_evaluation_error_divide_by_zero() {
        let err = map_evaluation_error(&EvaluationError::DivideByZero);
        assert_eq!(err.code, "DIVIDE_BY_ZERO");
    }

    #[test]
    fn test_map_evaluation_error_invalid_type() {
        let err = map_evaluation_error(&EvaluationError::InvalidType);
        assert_eq!(err.code, "TYPE_ERROR");
    }

    #[test]
    fn test_map_evaluation_error_account_not_found() {
        let err = map_evaluation_error(&EvaluationError::StorageError(
            StorageError::AccountNotFound("foo".to_string()),
        ));
        assert_eq!(err.code, "ACCOUNT_NOT_FOUND");
    }

    #[test]
    fn test_map_evaluation_error_entity_not_found() {
        let err = map_evaluation_error(&EvaluationError::StorageError(
            StorageError::EntityNotFound("bar".to_string()),
        ));
        assert_eq!(err.code, "ENTITY_NOT_FOUND");
    }

    #[test]
    fn test_map_evaluation_error_invalid_argument() {
        let err = map_evaluation_error(&EvaluationError::InvalidArgument("bad arg".to_string()));
        assert_eq!(err.code, "INVALID_ARGUMENT");
    }

    #[test]
    fn test_map_evaluation_error_invalid_argument_count() {
        let err = map_evaluation_error(&EvaluationError::InvalidArgumentCount(
            "expected 2, got 3".to_string(),
        ));
        assert_eq!(err.code, "INVALID_ARGUMENT_COUNT");
    }

    #[test]
    fn test_map_evaluation_error_no_rate_found() {
        let err = map_evaluation_error(&EvaluationError::NoRateFound);
        assert_eq!(err.code, "NO_RATE_FOUND");
    }

    #[test]
    fn test_map_evaluation_error_general() {
        let err = map_evaluation_error(&EvaluationError::General(
            "something went wrong".to_string(),
        ));
        assert_eq!(err.code, "GENERAL_ERROR");
        assert!(err.message.contains("something went wrong"));
    }

    #[test]
    fn test_map_evaluation_error_unknown_identifier() {
        let err = map_evaluation_error(&EvaluationError::UnknownIdentifier("x".to_string()));
        assert_eq!(err.code, "UNKNOWN_IDENTIFIER");
    }

    #[test]
    fn test_map_storage_error_rate_not_found() {
        let err = map_storage_error(&StorageError::RateNotFound("usd".to_string()));
        assert_eq!(err.code, "RATE_NOT_FOUND");
    }

    #[test]
    fn test_map_storage_error_no_active_transaction() {
        let err = map_storage_error(&StorageError::NoActiveTransaction);
        assert_eq!(err.code, "TRANSACTION_ERROR");
    }

    #[test]
    fn test_map_storage_error_entity_already_exists() {
        let err = map_storage_error(&StorageError::EntityAlreadyExists("dup".to_string()));
        assert_eq!(err.code, "ENTITY_ALREADY_EXISTS");
    }

    #[test]
    fn test_map_storage_error_no_rate_found() {
        let err = map_storage_error(&StorageError::NoRateFound);
        assert_eq!(err.code, "NO_RATE_FOUND");
    }

    #[test]
    fn test_map_storage_error_database_error() {
        let err = map_storage_error(&StorageError::DatabaseError("db exploded".to_string()));
        assert_eq!(err.code, "STORAGE_ERROR");
        assert_eq!(err.message, "Internal storage error");
    }

    #[test]
    fn test_map_storage_error_other() {
        let err = map_storage_error(&StorageError::Other("misc".to_string()));
        assert_eq!(err.code, "STORAGE_ERROR");
    }

    #[test]
    fn test_levenshtein_exact() {
        assert_eq!(levenshtein("hello", "hello"), 0);
    }

    #[test]
    fn test_levenshtein_one_off() {
        assert_eq!(levenshtein("hello", "hallo"), 1);
    }

    #[test]
    fn test_levenshtein_different() {
        assert!(levenshtein("abc", "xyz") > 2);
    }

    #[test]
    fn test_levenshtein_empty() {
        assert_eq!(levenshtein("", "abc"), 3);
        assert_eq!(levenshtein("abc", ""), 3);
        assert_eq!(levenshtein("", ""), 0);
    }

    #[test]
    fn test_find_closest_match_found() {
        let result = find_closest_match("balnce", &["balance", "statement", "round"]);
        assert!(result.is_some());
        assert!(result.unwrap().contains("balance"));
    }

    #[test]
    fn test_find_closest_match_not_found() {
        let result = find_closest_match("zzzzzzz", &["balance", "statement", "round"]);
        assert!(result.is_none());
    }

    #[test]
    fn test_find_closest_match_empty_candidates() {
        let result = find_closest_match("balance", &[]);
        assert!(result.is_none());
    }

    #[test]
    fn test_error_response_structure() {
        let err = ApiErrorDto {
            code: "TEST".to_string(),
            message: "test message".to_string(),
            details: None,
        };
        let resp = error_response(err);
        assert!(!resp.success);
        assert!(resp.results.is_empty());
        assert!(resp.error.is_some());
        assert_eq!(resp.metadata.statements_executed, 0);
        assert_eq!(resp.metadata.journals_created, 0);
    }
}
