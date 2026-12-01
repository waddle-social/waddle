//! Owned value and row types; the only data types crossing the actor boundary.

use std::sync::Arc;

use crate::tenant_db::error::TenantDbError;

/// An owned SQL value.
#[derive(Debug, Clone, PartialEq)]
pub enum Value {
    Null,
    Integer(i64),
    Real(f64),
    Text(String),
    Blob(Vec<u8>),
}

impl Value {
    pub(crate) fn to_turso(&self) -> turso::Value {
        match self {
            Self::Null => turso::Value::Null,
            Self::Integer(v) => turso::Value::Integer(*v),
            Self::Real(v) => turso::Value::Real(*v),
            Self::Text(v) => turso::Value::Text(v.clone()),
            Self::Blob(v) => turso::Value::Blob(v.clone()),
        }
    }

    pub(crate) fn from_turso(value: turso::Value) -> Self {
        match value {
            turso::Value::Null => Self::Null,
            turso::Value::Integer(v) => Self::Integer(v),
            turso::Value::Real(v) => Self::Real(v),
            turso::Value::Text(v) => Self::Text(v),
            turso::Value::Blob(v) => Self::Blob(v),
        }
    }
}

macro_rules! value_from_int {
    ($($t:ty),*) => {$(
        impl From<$t> for Value {
            fn from(v: $t) -> Self {
                Self::Integer(i64::from(v))
            }
        }
    )*};
}
value_from_int!(i8, i16, i32, i64, u8, u16, u32, bool);

impl From<f64> for Value {
    fn from(v: f64) -> Self {
        Self::Real(v)
    }
}
impl From<&str> for Value {
    fn from(v: &str) -> Self {
        Self::Text(v.to_owned())
    }
}
impl From<String> for Value {
    fn from(v: String) -> Self {
        Self::Text(v)
    }
}
impl From<Vec<u8>> for Value {
    fn from(v: Vec<u8>) -> Self {
        Self::Blob(v)
    }
}
impl From<&[u8]> for Value {
    fn from(v: &[u8]) -> Self {
        Self::Blob(v.to_vec())
    }
}
impl<T: Into<Value>> From<Option<T>> for Value {
    fn from(v: Option<T>) -> Self {
        v.map_or(Self::Null, Into::into)
    }
}

/// One result row with its column names.
#[derive(Debug, Clone, PartialEq)]
pub struct Row {
    columns: Arc<[String]>,
    values: Vec<Value>,
}

impl Row {
    pub(crate) fn new(columns: Arc<[String]>, values: Vec<Value>) -> Self {
        Self { columns, values }
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.values.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.values.is_empty()
    }

    #[must_use]
    pub fn columns(&self) -> &[String] {
        &self.columns
    }

    #[must_use]
    pub fn values(&self) -> &[Value] {
        &self.values
    }

    #[must_use]
    pub fn into_values(self) -> Vec<Value> {
        self.values
    }

    #[must_use]
    pub fn value(&self, idx: usize) -> Option<&Value> {
        self.values.get(idx)
    }

    /// Index of a column by name.
    #[must_use]
    pub fn index_of(&self, name: &str) -> Option<usize> {
        self.columns.iter().position(|c| c == name)
    }

    fn at(&self, idx: usize) -> Result<&Value, TenantDbError> {
        self.values
            .get(idx)
            .ok_or_else(|| TenantDbError::RowAccess(format!("column {idx} out of range")))
    }

    /// Integer column (NULL is an error; use [`Row::opt_i64`]).
    pub fn i64(&self, idx: usize) -> Result<i64, TenantDbError> {
        match self.at(idx)? {
            Value::Integer(v) => Ok(*v),
            other => Err(TenantDbError::RowAccess(format!(
                "column {idx} is not an integer: {other:?}"
            ))),
        }
    }

    pub fn opt_i64(&self, idx: usize) -> Result<Option<i64>, TenantDbError> {
        match self.at(idx)? {
            Value::Null => Ok(None),
            _ => self.i64(idx).map(Some),
        }
    }

    pub fn text(&self, idx: usize) -> Result<&str, TenantDbError> {
        match self.at(idx)? {
            Value::Text(v) => Ok(v),
            other => Err(TenantDbError::RowAccess(format!(
                "column {idx} is not text: {other:?}"
            ))),
        }
    }

    pub fn opt_text(&self, idx: usize) -> Result<Option<&str>, TenantDbError> {
        match self.at(idx)? {
            Value::Null => Ok(None),
            _ => self.text(idx).map(Some),
        }
    }

    pub fn blob(&self, idx: usize) -> Result<&[u8], TenantDbError> {
        match self.at(idx)? {
            Value::Blob(v) => Ok(v),
            other => Err(TenantDbError::RowAccess(format!(
                "column {idx} is not a blob: {other:?}"
            ))),
        }
    }

    pub fn f64(&self, idx: usize) -> Result<f64, TenantDbError> {
        match self.at(idx)? {
            Value::Real(v) => Ok(*v),
            other => Err(TenantDbError::RowAccess(format!(
                "column {idx} is not a real: {other:?}"
            ))),
        }
    }
}

/// Build a `Vec<Value>` of positional parameters: `tenant_params![1, "a", None::<i64>]`.
#[macro_export]
macro_rules! tenant_params {
    () => { ::std::vec::Vec::<$crate::tenant_db::Value>::new() };
    ($($v:expr),+ $(,)?) => {
        ::std::vec![$($crate::tenant_db::Value::from($v)),+]
    };
}
