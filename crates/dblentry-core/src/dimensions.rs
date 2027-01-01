//! Persist scalar dimension values without collapsing unlike types. The
//! legacy SQL format retained only text, so untyped rows remain strings.
use crate::{decimal::decimal_value, DataValue, StorageError};
use std::sync::Arc;
use time::Date;

pub fn encode(value: &DataValue) -> Result<(&'static str, String), StorageError> {
    Ok(match value {
        DataValue::String(text) => ("string", text.to_string()),
        DataValue::Int(n) => ("int", n.to_string()),
        DataValue::Money(n) => ("money", n.normalize().to_string()),
        DataValue::Percentage(n) => ("percentage", n.normalize().to_string()),
        DataValue::Date(day) => ("date", day.to_julian_day().to_string()),
        DataValue::AccountId(id) => ("account", id.to_string()),
        DataValue::Bool(b) => ("bool", b.to_string()),
        DataValue::Null => ("null", String::new()),
        _ => {
            return Err(StorageError::Other(
                "dimension value must be a scalar".into(),
            ))
        }
    })
}

pub fn decode(kind: &str, text: &str) -> Result<Arc<DataValue>, StorageError> {
    let invalid = || StorageError::DatabaseError("invalid stored dimension".into());
    Ok(Arc::new(match kind {
        "string" => DataValue::String(text.into()),
        "int" => DataValue::Int(text.parse().map_err(|_| invalid())?),
        "money" => DataValue::Money(decimal_value(text)?),
        "percentage" => DataValue::Percentage(decimal_value(text)?),
        "date" => DataValue::Date(
            Date::from_julian_day(text.parse().map_err(|_| invalid())?).map_err(|_| invalid())?,
        ),
        "account" => DataValue::AccountId(text.into()),
        "bool" => DataValue::Bool(text.parse().map_err(|_| invalid())?),
        "null" if text.is_empty() => DataValue::Null,
        _ => return Err(invalid()),
    }))
}
