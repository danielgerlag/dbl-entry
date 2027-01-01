use serde::Serialize;

pub mod v1;

/// Text-format FQL response (backwards-compatible with unversioned `/fql` endpoint).
#[derive(Serialize)]
pub struct TextFqlResponse {
    pub success: bool,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub results: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    pub metadata: TextFqlMetadata,
}

#[derive(Serialize)]
pub struct TextFqlMetadata {
    pub statements_executed: usize,
    pub journals_created: usize,
}

use crate::{evaluator::EvaluationError, storage::StorageError};
use axum::http::StatusCode;

/// Shared by legacy FQL, v1, REST, generated FQL and batch entries.
pub fn evaluation_status(error: &EvaluationError) -> StatusCode {
    use EvaluationError as E;
    use StorageError as S;
    match error {
        E::Internal(_) | E::StorageError(S::IOError(_) | S::DatabaseError(_)) => {
            StatusCode::INTERNAL_SERVER_ERROR
        }
        E::StorageError(S::DuplicateAccount(_) | S::EntityAlreadyExists(_)) => StatusCode::CONFLICT,
        E::NoRateFound
        | E::StorageError(
            S::AccountNotFound(_) | S::EntityNotFound(_) | S::RateNotFound(_) | S::NoRateFound,
        ) => StatusCode::NOT_FOUND,
        E::DivideByZero
        | E::General(_)
        | E::StorageError(S::Other(_) | S::UnbalancedJournal(_) | S::AmountPrecision) => {
            StatusCode::UNPROCESSABLE_ENTITY
        }
        E::InvalidType
        | E::InvalidArgument(_)
        | E::InvalidArgumentCount(_)
        | E::UnknownFunction(_)
        | E::UnknownIdentifier(_)
        | E::StorageError(S::NoActiveTransaction) => StatusCode::BAD_REQUEST,
    }
}

pub fn public_error(error: &EvaluationError) -> String {
    if evaluation_status(error).is_server_error() {
        tracing::error!(%error, "Request execution failed");
        "Internal execution error".into()
    } else {
        error.to_string()
    }
}

/// A partial filter must never turn a scoped report into an unfiltered one.
pub fn report_dimension(key: Option<&str>, value: Option<&str>) -> Result<String, &'static str> {
    match (key, value) {
        (None, None) => Ok(String::new()),
        (Some(key), Some(value)) => {
            let mut chars = key.chars();
            if !chars.next().is_some_and(|c| c.is_ascii_alphabetic())
                || !chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
            {
                return Err("Invalid dimension key");
            }
            Ok(format!(", {key}='{}'", value.replace('\'', "''")))
        }
        _ => Err("Supply both dimension_key and dimension_value or omit both"),
    }
}
