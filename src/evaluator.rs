use dblentry_core::decimal::{add_amount, decimal_value, multiply_amount};
use std::{collections::BTreeMap, sync::Arc};

use rust_decimal::{Decimal, MathematicalOps};
use time::Date;

use crate::{
    ast,
    display::format_data_value,
    function_registry::{Function, FunctionRegistry},
    models::DataValue,
    storage::{StorageBackend, StorageError},
};

use thiserror::Error;

#[derive(Debug, Error)]
pub enum EvaluationError {
    #[error("division by zero")]
    DivideByZero,
    #[error("invalid type")]
    InvalidType,
    #[error("unknown identifier: {0}")]
    UnknownIdentifier(String),
    #[error("unknown function: {0}")]
    UnknownFunction(String),
    #[error("invalid argument: {0}")]
    InvalidArgument(String),
    #[error("invalid argument count: {0}")]
    InvalidArgumentCount(String),
    #[error("storage error: {0}")]
    StorageError(#[from] StorageError),
    #[error("no rate found for the given date")]
    NoRateFound,
    #[error("{0}")]
    General(String),
    #[error("{0}")]
    Internal(String),
}

pub type QueryVariables = BTreeMap<Arc<str>, DataValue>;

pub trait MyToString {
    fn to_string(&self) -> String;
}

impl MyToString for QueryVariables {
    fn to_string(&self) -> String {
        let mut result = String::new();
        for (key, value) in self {
            result.push_str(key);
            result.push('=');
            result.push_str(&format_data_value(value));
            result.push('\n');
        }
        result
    }
}

#[derive(Debug, Clone)]
pub struct ExpressionEvaluationContext {
    effective_date: Date,
    variables: QueryVariables,
    entity_id: Arc<str>,
}

impl ExpressionEvaluationContext {
    pub fn new(
        effective_date: Date,
        variables: QueryVariables,
        entity_id: Arc<str>,
    ) -> ExpressionEvaluationContext {
        ExpressionEvaluationContext {
            effective_date,
            variables,
            entity_id,
        }
    }

    pub fn replace_variables(&mut self, new_data: QueryVariables) {
        self.variables = new_data;
    }

    pub fn get_variable(&self, name: &str) -> Option<&DataValue> {
        self.variables.get(name)
    }

    pub fn clone_variables(&self) -> QueryVariables {
        self.variables.clone()
    }

    pub fn set_effective_date(&mut self, date: Date) {
        self.effective_date = date;
    }

    pub fn get_effective_date(&self) -> Date {
        self.effective_date
    }

    pub fn get_entity_id(&self) -> &str {
        &self.entity_id
    }
}

pub struct ExpressionEvaluator {
    function_registry: Arc<FunctionRegistry>,
    storage: Arc<dyn StorageBackend>,
}

impl ExpressionEvaluator {
    pub fn new(
        function_registry: Arc<FunctionRegistry>,
        storage: Arc<dyn StorageBackend>,
    ) -> ExpressionEvaluator {
        ExpressionEvaluator {
            function_registry,
            storage,
        }
    }

    pub fn evaluate_expression(
        &self,
        context: &ExpressionEvaluationContext,
        expression: &ast::Expression,
    ) -> Result<DataValue, EvaluationError> {
        match expression {
            ast::Expression::UnaryExpression(expression) => {
                self.evaluate_unary_expression(context, expression)
            }
            ast::Expression::BinaryExpression(expression) => {
                self.evaluate_binary_expression(context, expression)
            }
            ast::Expression::VariadicExpression(expression) => {
                self.evaluate_variadic_expression(context, expression)
            }
        }
    }

    pub fn evaluate_predicate(
        &self,
        context: &ExpressionEvaluationContext,
        expression: &ast::Expression,
    ) -> Result<bool, EvaluationError> {
        let value = self.evaluate_expression(context, expression)?;
        match value {
            DataValue::Bool(b) => Ok(b),
            _ => Ok(false),
        }
    }

    pub fn evaluate_projection_field(
        &self,
        context: &ExpressionEvaluationContext,
        expression: &ast::Expression,
    ) -> Result<(String, DataValue), EvaluationError> {
        let value = self.evaluate_expression(context, expression)?;
        let alias = match expression {
            ast::Expression::UnaryExpression(expression) => match expression {
                ast::UnaryExpression::Property { name: _, key } => key,
                ast::UnaryExpression::Parameter(p) => p,
                ast::UnaryExpression::Alias { source: _, alias } => alias,
                ast::UnaryExpression::Identifier(id) => id,
                _ => "expression",
            },
            ast::Expression::BinaryExpression(_) => "expression",
            ast::Expression::VariadicExpression(_) => "expression",
        };

        Ok((alias.to_string(), value))
    }

    fn evaluate_unary_expression(
        &self,
        context: &ExpressionEvaluationContext,
        expression: &ast::UnaryExpression,
    ) -> Result<DataValue, EvaluationError> {
        let result = match expression {
            ast::UnaryExpression::Not(expression) => {
                DataValue::Bool(!self.evaluate_predicate(context, expression)?)
            }
            ast::UnaryExpression::Exists(expr) => {
                let val = self.evaluate_expression(context, expr)?;
                DataValue::Bool(!val.is_null())
            }
            ast::UnaryExpression::IsNull(e) => {
                DataValue::Bool(self.evaluate_expression(context, e)?.is_null())
            }
            ast::UnaryExpression::IsNotNull(e) => {
                DataValue::Bool(!self.evaluate_expression(context, e)?.is_null())
            }
            ast::UnaryExpression::Literal(l) => match l {
                ast::Literal::Boolean(b) => DataValue::Bool(*b),
                ast::Literal::Text(t) => DataValue::String(t.clone()),
                ast::Literal::Null => DataValue::Null,
                ast::Literal::Integer(i) => DataValue::Int(*i),
                ast::Literal::Real(r) => DataValue::Money(
                    decimal_value(r)
                        .map_err(|e| EvaluationError::InvalidArgument(e.to_string()))?,
                ),
                ast::Literal::Date(d) => DataValue::Date(*d),
                ast::Literal::Account(a) => DataValue::AccountId(a.clone()),
                ast::Literal::Percentage(p) => DataValue::Percentage(
                    decimal_value(p)
                        .map_err(|e| EvaluationError::InvalidArgument(e.to_string()))?,
                ),
            },
            ast::UnaryExpression::Property { name, key } => match context.get_variable(name) {
                Some(DataValue::Map(o)) => match o.get(key) {
                    Some(v) => v.clone(),
                    None => DataValue::Null,
                },
                _ => DataValue::Null,
            },
            ast::UnaryExpression::Parameter(p) => match context.get_variable(p) {
                Some(v) => v.clone(),
                None => DataValue::Null,
            },
            ast::UnaryExpression::Alias { source, alias: _ } => {
                self.evaluate_expression(context, source)?
            }
            ast::UnaryExpression::Identifier(ident) => match context.get_variable(ident) {
                Some(value) => value.clone(),
                None => return Err(EvaluationError::UnknownIdentifier(ident.to_string())),
            },
            ast::UnaryExpression::DimensionExpression(d) => {
                let value = self.evaluate_expression(context, &d.value)?;
                DataValue::Dimension((d.id.clone(), Arc::new(value)))
            }
            ast::UnaryExpression::Rate(rate) => {
                let val = self.storage.get_rate(
                    context.get_entity_id(),
                    rate.as_ref(),
                    context.get_effective_date(),
                )?;
                DataValue::Percentage(val)
            }
        };
        Ok(result)
    }

    fn evaluate_binary_expression(
        &self,
        context: &ExpressionEvaluationContext,
        expression: &ast::BinaryExpression,
    ) -> Result<DataValue, EvaluationError> {
        let result = match expression {
            ast::BinaryExpression::And(c1, c2) => DataValue::Bool(
                self.evaluate_predicate(context, c1)? && self.evaluate_predicate(context, c2)?,
            ),
            ast::BinaryExpression::Or(c1, c2) => DataValue::Bool(
                self.evaluate_predicate(context, c1)? || self.evaluate_predicate(context, c2)?,
            ),
            ast::BinaryExpression::Eq(e1, e2) => match (
                self.evaluate_expression(context, e1)?,
                self.evaluate_expression(context, e2)?,
            ) {
                (DataValue::Int(n1), DataValue::Int(n2)) => DataValue::Bool(n1 == n2),
                (DataValue::Money(n1), DataValue::Money(n2)) => DataValue::Bool(n1 == n2),
                (DataValue::Date(n1), DataValue::Date(n2)) => DataValue::Bool(n1 == n2),
                (DataValue::String(s1), DataValue::String(s2)) => DataValue::Bool(s1 == s2),
                (DataValue::Bool(b1), DataValue::Bool(b2)) => DataValue::Bool(b1 == b2),
                (DataValue::Null, DataValue::Null) => DataValue::Bool(true),
                //(QueryValue::List(a1), QueryValue::List(a2)) => QueryValue::Bool(a1 == a2),
                _ => DataValue::Bool(false),
            },
            ast::BinaryExpression::Ne(e1, e2) => match (
                self.evaluate_expression(context, e1)?,
                self.evaluate_expression(context, e2)?,
            ) {
                (DataValue::Int(n1), DataValue::Int(n2)) => DataValue::Bool(n1 != n2),
                (DataValue::Money(n1), DataValue::Money(n2)) => DataValue::Bool(n1 != n2),
                (DataValue::Date(n1), DataValue::Date(n2)) => DataValue::Bool(n1 != n2),
                (DataValue::String(s1), DataValue::String(s2)) => DataValue::Bool(s1 != s2),
                (DataValue::Bool(b1), DataValue::Bool(b2)) => DataValue::Bool(b1 != b2),
                (DataValue::Null, DataValue::Null) => DataValue::Bool(false),
                //(QueryValue::List(a1), QueryValue::List(a2)) => QueryValue::Bool(a1 != a2),
                _ => DataValue::Bool(false),
            },
            ast::BinaryExpression::Lt(e1, e2) => match (
                self.evaluate_expression(context, e1)?,
                self.evaluate_expression(context, e2)?,
            ) {
                (DataValue::Int(n1), DataValue::Int(n2)) => DataValue::Bool(n1 < n2),
                (DataValue::Money(n1), DataValue::Money(n2)) => DataValue::Bool(n1 < n2),
                (DataValue::Date(n1), DataValue::Date(n2)) => DataValue::Bool(n1 < n2),
                _ => DataValue::Bool(false),
            },
            ast::BinaryExpression::Le(e1, e2) => match (
                self.evaluate_expression(context, e1)?,
                self.evaluate_expression(context, e2)?,
            ) {
                (DataValue::Int(n1), DataValue::Int(n2)) => DataValue::Bool(n1 <= n2),
                (DataValue::Money(n1), DataValue::Money(n2)) => DataValue::Bool(n1 <= n2),
                (DataValue::Date(n1), DataValue::Date(n2)) => DataValue::Bool(n1 <= n2),
                _ => DataValue::Bool(false),
            },
            ast::BinaryExpression::Gt(e1, e2) => match (
                self.evaluate_expression(context, e1)?,
                self.evaluate_expression(context, e2)?,
            ) {
                (DataValue::Int(n1), DataValue::Int(n2)) => DataValue::Bool(n1 > n2),
                (DataValue::Money(n1), DataValue::Money(n2)) => DataValue::Bool(n1 > n2),
                (DataValue::Date(n1), DataValue::Date(n2)) => DataValue::Bool(n1 > n2),
                _ => DataValue::Bool(false),
            },
            ast::BinaryExpression::Ge(e1, e2) => match (
                self.evaluate_expression(context, e1)?,
                self.evaluate_expression(context, e2)?,
            ) {
                (DataValue::Int(n1), DataValue::Int(n2)) => DataValue::Bool(n1 >= n2),
                (DataValue::Money(n1), DataValue::Money(n2)) => DataValue::Bool(n1 >= n2),
                (DataValue::Date(n1), DataValue::Date(n2)) => DataValue::Bool(n1 >= n2),
                _ => DataValue::Bool(false),
            },
            ast::BinaryExpression::Add(e1, e2) => {
                let n1 = self.evaluate_expression(context, e1)?;
                let n2 = self.evaluate_expression(context, e2)?;
                match (n1, n2) {
                    (DataValue::Int(n1), DataValue::Int(n2)) => DataValue::Int(n1 + n2),
                    (DataValue::Money(n1), DataValue::Money(n2)) => {
                        DataValue::Money(add_amount(n1, n2)?)
                    }
                    (DataValue::Int(n1), DataValue::Money(n2)) => {
                        DataValue::Money(add_amount(Decimal::from(n1), n2)?)
                    }
                    (DataValue::Money(n1), DataValue::Int(n2)) => {
                        DataValue::Money(add_amount(n1, Decimal::from(n2))?)
                    }
                    //(QueryValue::Date(d1), QueryValue::Date(d2)) => QueryValue::Date(d1.add(d2)),
                    (DataValue::Int(n1), DataValue::String(s2)) => {
                        DataValue::String(Arc::from(n1.to_string() + &s2))
                    }
                    (DataValue::String(s1), DataValue::Bool(b2)) => {
                        DataValue::String(Arc::from(s1.to_string() + &b2.to_string()))
                    }
                    (DataValue::String(s1), DataValue::Int(n2)) => {
                        DataValue::String(Arc::from(s1.to_string() + &n2.to_string()))
                    }
                    (DataValue::String(s1), DataValue::String(s2)) => {
                        DataValue::String(Arc::from(s1.to_string() + &s2))
                    }
                    _ => DataValue::Null,
                }
            }
            ast::BinaryExpression::Subtract(e1, e2) => {
                let n1 = self.evaluate_expression(context, e1)?;
                let n2 = self.evaluate_expression(context, e2)?;
                match (n1, n2) {
                    (DataValue::Int(n1), DataValue::Int(n2)) => DataValue::Int(n1 - n2),
                    (DataValue::Money(n1), DataValue::Money(n2)) => {
                        DataValue::Money(add_amount(n1, -n2)?)
                    }
                    (DataValue::Int(n1), DataValue::Money(n2)) => {
                        DataValue::Money(add_amount(Decimal::from(n1), -n2)?)
                    }
                    (DataValue::Money(n1), DataValue::Int(n2)) => {
                        DataValue::Money(add_amount(n1, -Decimal::from(n2))?)
                    }
                    _ => DataValue::Null,
                }
            }
            ast::BinaryExpression::Multiply(e1, e2) => {
                let n1 = self.evaluate_expression(context, e1)?;
                let n2 = self.evaluate_expression(context, e2)?;
                match (n1, n2) {
                    (DataValue::Int(n1), DataValue::Int(n2)) => DataValue::Int(n1 * n2),
                    (DataValue::Money(n1), DataValue::Money(n2)) => {
                        DataValue::Money(multiply_amount(n1, n2)?)
                    }
                    (DataValue::Int(n1), DataValue::Money(n2)) => {
                        DataValue::Money(multiply_amount(Decimal::from(n1), n2)?)
                    }
                    (DataValue::Money(n1), DataValue::Int(n2)) => {
                        DataValue::Money(multiply_amount(n1, Decimal::from(n2))?)
                    }
                    _ => DataValue::Null,
                }
            }
            ast::BinaryExpression::Divide(e1, e2) => {
                let n1 = self.evaluate_expression(context, e1)?;
                let n2 = self.evaluate_expression(context, e2)?;
                // Check for division by zero
                match &n2 {
                    DataValue::Int(v) if *v == 0 => return Err(EvaluationError::DivideByZero),
                    DataValue::Money(v) if v.is_zero() => {
                        return Err(EvaluationError::DivideByZero)
                    }
                    _ => {}
                }
                match (n1, n2) {
                    (DataValue::Int(n1), DataValue::Int(n2)) => DataValue::Int(n1 / n2),
                    (DataValue::Money(n1), DataValue::Money(n2)) => DataValue::Money(n1 / n2),
                    (DataValue::Int(n1), DataValue::Money(n2)) => {
                        DataValue::Money(Decimal::from(n1) / n2)
                    }
                    (DataValue::Money(n1), DataValue::Int(n2)) => {
                        DataValue::Money(n1 / Decimal::from(n2))
                    }
                    _ => DataValue::Null,
                }
            }
            ast::BinaryExpression::In(e1, e2) => {
                let e1 = self.evaluate_expression(context, e1)?;
                match self.evaluate_expression(context, e2)? {
                    DataValue::List(a) => DataValue::Bool(a.contains(&e1)),
                    _ => return Err(EvaluationError::InvalidType),
                }
            }
            ast::BinaryExpression::Modulo(e1, e2) => {
                let n1 = self.evaluate_expression(context, e1)?;
                let n2 = self.evaluate_expression(context, e2)?;
                match &n2 {
                    DataValue::Int(v) if *v == 0 => return Err(EvaluationError::DivideByZero),
                    DataValue::Money(v) if v.is_zero() => {
                        return Err(EvaluationError::DivideByZero)
                    }
                    _ => {}
                }
                match (n1, n2) {
                    (DataValue::Int(n1), DataValue::Int(n2)) => DataValue::Int(n1 % n2),
                    (DataValue::Money(n1), DataValue::Money(n2)) => DataValue::Money(n1 % n2),
                    (DataValue::Int(n1), DataValue::Money(n2)) => {
                        DataValue::Money(Decimal::from(n1) % n2)
                    }
                    (DataValue::Money(n1), DataValue::Int(n2)) => {
                        DataValue::Money(n1 % Decimal::from(n2))
                    }
                    _ => DataValue::Null,
                }
            }
            ast::BinaryExpression::Exponent(e1, e2) => {
                let n1 = self.evaluate_expression(context, e1)?;
                let n2 = self.evaluate_expression(context, e2)?;
                match (n1, n2) {
                    (DataValue::Int(n1), DataValue::Int(n2)) => {
                        if n2 >= 0 {
                            DataValue::Int(n1.pow(n2 as u32))
                        } else {
                            // Use Decimal to avoid f64 precision loss
                            Decimal::from(n1)
                                .checked_powd(Decimal::from(n2))
                                .map(DataValue::Money)
                                .unwrap_or(DataValue::Null)
                        }
                    }
                    (DataValue::Money(n1), DataValue::Int(n2)) => n1
                        .checked_powd(Decimal::from(n2))
                        .map(DataValue::Money)
                        .unwrap_or(DataValue::Null),
                    (DataValue::Int(n1), DataValue::Money(n2)) => Decimal::from(n1)
                        .checked_powd(n2)
                        .map(DataValue::Money)
                        .unwrap_or(DataValue::Null),
                    (DataValue::Money(n1), DataValue::Money(n2)) => n1
                        .checked_powd(n2)
                        .map(DataValue::Money)
                        .unwrap_or(DataValue::Null),
                    _ => DataValue::Null,
                }
            }
        };
        Ok(result)
    }

    fn evaluate_variadic_expression(
        &self,
        context: &ExpressionEvaluationContext,
        expression: &ast::VariadicExpression,
    ) -> Result<DataValue, EvaluationError> {
        match expression {
            ast::VariadicExpression::FunctionExpression(func) => {
                self.evaluate_function_expression(context, func)
            }
            ast::VariadicExpression::CaseExpression(case) => {
                self.evaluate_case_expression(context, case)
            }
            ast::VariadicExpression::ListExpression(list) => {
                self.evaluate_list_expression(context, list)
            }
        }
    }

    fn evaluate_function_expression(
        &self,
        context: &ExpressionEvaluationContext,
        expression: &ast::FunctionExpression,
    ) -> Result<DataValue, EvaluationError> {
        let mut values = Vec::new();
        for arg in &expression.args {
            values.push(self.evaluate_expression(context, arg)?);
        }

        let result = match self.function_registry.get_function(&expression.name) {
            Some(function) => match function.as_ref() {
                Function::Scalar(scalar) => scalar.call(context, values)?,
            },
            None => {
                return Err(EvaluationError::UnknownFunction(
                    expression.name.to_string(),
                ))
            }
        };

        Ok(result)
    }

    fn evaluate_case_expression(
        &self,
        context: &ExpressionEvaluationContext,
        expression: &ast::CaseExpression,
    ) -> Result<DataValue, EvaluationError> {
        let match_ = match expression.match_ {
            Some(ref match_) => Some(self.evaluate_expression(context, match_)?),
            None => None,
        };

        for when in &expression.when {
            match match_ {
                Some(ref match_) => {
                    let condition = self.evaluate_expression(context, &when.0)?;
                    if condition == *match_ {
                        return self.evaluate_expression(context, &when.1);
                    }
                }
                None => {
                    let condition = self.evaluate_predicate(context, &when.0)?;
                    if condition {
                        return self.evaluate_expression(context, &when.1);
                    }
                }
            }
        }

        match expression.else_ {
            Some(ref else_) => Ok(self.evaluate_expression(context, else_)?),
            None => Ok(DataValue::Null),
        }
    }

    fn evaluate_list_expression(
        &self,
        context: &ExpressionEvaluationContext,
        expression: &ast::ListExpression,
    ) -> Result<DataValue, EvaluationError> {
        let mut result = Vec::new();
        for e in &expression.elements {
            result.push(self.evaluate_expression(context, e)?);
        }

        Ok(DataValue::List(result))
    }
}
