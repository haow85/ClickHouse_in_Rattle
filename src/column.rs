//! Vectorised (columnar) value containers and primitive column operations.
//!
//! Every [`Column`] is a typed contiguous array, mirroring ClickHouse's
//! `IColumn` family. Expressions are evaluated block-at-a-time on whole
//! columns rather than row-by-row.

use std::cmp::Ordering;

use crate::error::{DbError, Result};
use crate::types::{compare_values, DataType, KeyValue, Value};

/// Applies the same vector expression to whichever typed vector a column
/// holds. The caller supplies the element binding (`|v| ...`) so hygiene is
/// preserved.
macro_rules! map_col {
    ($self:expr, |$v:ident| $body:expr) => {
        match $self {
            Column::UInt8($v) => Column::UInt8($body),
            Column::UInt16($v) => Column::UInt16($body),
            Column::UInt32($v) => Column::UInt32($body),
            Column::UInt64($v) => Column::UInt64($body),
            Column::Int8($v) => Column::Int8($body),
            Column::Int16($v) => Column::Int16($body),
            Column::Int32($v) => Column::Int32($body),
            Column::Int64($v) => Column::Int64($body),
            Column::Float32($v) => Column::Float32($body),
            Column::Float64($v) => Column::Float64($body),
            Column::String($v) => Column::String($body),
        }
    };
}

/// Comparison operators usable on columns.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CmpOp {
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
}

/// Arithmetic operators usable on columns.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ArithOp {
    Add,
    Sub,
    Mul,
    Div,
    Mod,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Column {
    UInt8(Vec<u8>),
    UInt16(Vec<u16>),
    UInt32(Vec<u32>),
    UInt64(Vec<u64>),
    Int8(Vec<i8>),
    Int16(Vec<i16>),
    Int32(Vec<i32>),
    Int64(Vec<i64>),
    Float32(Vec<f32>),
    Float64(Vec<f64>),
    String(Vec<String>),
}

impl Column {
    pub fn empty(dtype: DataType) -> Column {
        match dtype {
            DataType::UInt8 => Column::UInt8(Vec::new()),
            DataType::UInt16 => Column::UInt16(Vec::new()),
            DataType::UInt32 => Column::UInt32(Vec::new()),
            DataType::UInt64 => Column::UInt64(Vec::new()),
            DataType::Int8 => Column::Int8(Vec::new()),
            DataType::Int16 => Column::Int16(Vec::new()),
            DataType::Int32 => Column::Int32(Vec::new()),
            DataType::Int64 => Column::Int64(Vec::new()),
            DataType::Float32 => Column::Float32(Vec::new()),
            DataType::Float64 => Column::Float64(Vec::new()),
            DataType::String => Column::String(Vec::new()),
        }
    }

    pub fn dtype(&self) -> DataType {
        match self {
            Column::UInt8(_) => DataType::UInt8,
            Column::UInt16(_) => DataType::UInt16,
            Column::UInt32(_) => DataType::UInt32,
            Column::UInt64(_) => DataType::UInt64,
            Column::Int8(_) => DataType::Int8,
            Column::Int16(_) => DataType::Int16,
            Column::Int32(_) => DataType::Int32,
            Column::Int64(_) => DataType::Int64,
            Column::Float32(_) => DataType::Float32,
            Column::Float64(_) => DataType::Float64,
            Column::String(_) => DataType::String,
        }
    }

    pub fn len(&self) -> usize {
        match self {
            Column::UInt8(v) => v.len(),
            Column::UInt16(v) => v.len(),
            Column::UInt32(v) => v.len(),
            Column::UInt64(v) => v.len(),
            Column::Int8(v) => v.len(),
            Column::Int16(v) => v.len(),
            Column::Int32(v) => v.len(),
            Column::Int64(v) => v.len(),
            Column::Float32(v) => v.len(),
            Column::Float64(v) => v.len(),
            Column::String(v) => v.len(),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Value at `row`. Panics when out of bounds (internal invariant).
    pub fn get(&self, row: usize) -> Value {
        match self {
            Column::UInt8(v) => Value::UInt(v[row] as u64),
            Column::UInt16(v) => Value::UInt(v[row] as u64),
            Column::UInt32(v) => Value::UInt(v[row] as u64),
            Column::UInt64(v) => Value::UInt(v[row]),
            Column::Int8(v) => Value::Int(v[row] as i64),
            Column::Int16(v) => Value::Int(v[row] as i64),
            Column::Int32(v) => Value::Int(v[row] as i64),
            Column::Int64(v) => Value::Int(v[row]),
            Column::Float32(v) => Value::Float(v[row] as f64),
            Column::Float64(v) => Value::Float(v[row]),
            Column::String(v) => Value::Str(v[row].clone()),
        }
    }

    /// Pushes a value that has already been cast to this column's type.
    fn push_repr(&mut self, value: &Value) -> Result<()> {
        let dtype = self.dtype();
        match (self, value) {
            (Column::UInt8(v), Value::UInt(x)) => v.push(*x as u8),
            (Column::UInt16(v), Value::UInt(x)) => v.push(*x as u16),
            (Column::UInt32(v), Value::UInt(x)) => v.push(*x as u32),
            (Column::UInt64(v), Value::UInt(x)) => v.push(*x),
            (Column::Int8(v), Value::Int(x)) => v.push(*x as i8),
            (Column::Int16(v), Value::Int(x)) => v.push(*x as i16),
            (Column::Int32(v), Value::Int(x)) => v.push(*x as i32),
            (Column::Int64(v), Value::Int(x)) => v.push(*x),
            (Column::Float32(v), Value::Float(x)) => v.push(*x as f32),
            (Column::Float64(v), Value::Float(x)) => v.push(*x),
            (Column::String(v), Value::Str(x)) => v.push(x.clone()),
            (_, other) => {
                return Err(DbError::new(format!(
                    "Internal type mismatch: cannot store {} in {} column",
                    other.to_plain_string(),
                    dtype.name()
                )))
            }
        }
        Ok(())
    }

    pub fn push(&mut self, value: &Value) -> Result<()> {
        let casted = value.cast_to(self.dtype())?;
        self.push_repr(&casted)
    }

    /// Builds a column of `dtype` from scalar values, converting each value
    /// with ClickHouse-style permissive casts.
    pub fn from_values(dtype: DataType, values: &[Value]) -> Result<Column> {
        let mut out = Column::empty(dtype);
        for value in values {
            let casted = value.cast_to(dtype).map_err(|e| {
                DbError::new(format!("{} (target column type {})", e, dtype.name()))
            })?;
            out.push_repr(&casted)?;
        }
        Ok(out)
    }

    /// Literal / constant column: repeats a value `rows` times using the
    /// value's natural type (`UInt64`, `Int64`, `Float64` or `String`).
    pub fn repeat(value: &Value, rows: usize) -> Column {
        match value {
            Value::UInt(x) => Column::UInt64(vec![*x; rows]),
            Value::Int(x) => Column::Int64(vec![*x; rows]),
            Value::Float(x) => Column::Float64(vec![*x; rows]),
            Value::Str(s) => Column::String(vec![s.clone(); rows]),
        }
    }

    pub fn cast(&self, dtype: DataType) -> Result<Column> {
        if self.dtype() == dtype {
            return Ok(self.clone());
        }
        let mut out = Column::empty(dtype);
        for i in 0..self.len() {
            let casted = self.get(i).cast_to(dtype)?;
            out.push_repr(&casted)?;
        }
        Ok(out)
    }

    pub fn filter(&self, mask: &[bool]) -> Column {
        map_col!(self, |v| {
            v.iter()
                .zip(mask.iter())
                .filter(|(_, keep)| **keep)
                .map(|(x, _)| x)
                .cloned()
                .collect()
        })
    }

    pub fn take(&self, indices: &[usize]) -> Column {
        map_col!(self, |v| indices.iter().map(|&i| v[i].clone()).collect())
    }

    /// Contiguous sub-column `[start, start + len)`.
    pub fn slice(&self, start: usize, len: usize) -> Column {
        let end = start + len;
        map_col!(self, |v| v[start..end].to_vec())
    }

    pub fn concat(&self, other: &Column) -> Result<Column> {
        let mut out = self.clone();
        match (&mut out, other) {
            (Column::UInt8(a), Column::UInt8(b)) => a.extend_from_slice(b),
            (Column::UInt16(a), Column::UInt16(b)) => a.extend_from_slice(b),
            (Column::UInt32(a), Column::UInt32(b)) => a.extend_from_slice(b),
            (Column::UInt64(a), Column::UInt64(b)) => a.extend_from_slice(b),
            (Column::Int8(a), Column::Int8(b)) => a.extend_from_slice(b),
            (Column::Int16(a), Column::Int16(b)) => a.extend_from_slice(b),
            (Column::Int32(a), Column::Int32(b)) => a.extend_from_slice(b),
            (Column::Int64(a), Column::Int64(b)) => a.extend_from_slice(b),
            (Column::Float32(a), Column::Float32(b)) => a.extend_from_slice(b),
            (Column::Float64(a), Column::Float64(b)) => a.extend_from_slice(b),
            (Column::String(a), Column::String(b)) => a.extend(b.iter().cloned()),
            _ => {
                return Err(DbError::new(format!(
                    "Cannot concatenate columns of types {} and {}",
                    self.dtype().name(),
                    other.dtype().name()
                )))
            }
        }
        Ok(out)
    }

    /// Interprets the column as a boolean condition (ClickHouse `UInt8`
    /// semantics: zero is false, any other number is true). Strings are
    /// rejected just like ClickHouse rejects `WHERE s`.
    pub fn truthy(&self) -> Result<Vec<bool>> {
        match self {
            Column::String(_) => Err(DbError::new(format!(
                "Illegal type {} of argument for logical operator",
                self.dtype().name()
            ))),
            _ => Ok(self.to_f64_vec()?.iter().map(|x| *x != 0.0).collect()),
        }
    }

    fn is_signed_kind(&self) -> bool {
        self.dtype().is_signed_int()
    }

    pub fn to_f64_vec(&self) -> Result<Vec<f64>> {
        let out = match self {
            Column::UInt8(v) => v.iter().map(|x| *x as f64).collect(),
            Column::UInt16(v) => v.iter().map(|x| *x as f64).collect(),
            Column::UInt32(v) => v.iter().map(|x| *x as f64).collect(),
            Column::UInt64(v) => v.iter().map(|x| *x as f64).collect(),
            Column::Int8(v) => v.iter().map(|x| *x as f64).collect(),
            Column::Int16(v) => v.iter().map(|x| *x as f64).collect(),
            Column::Int32(v) => v.iter().map(|x| *x as f64).collect(),
            Column::Int64(v) => v.iter().map(|x| *x as f64).collect(),
            Column::Float32(v) => v.iter().map(|x| *x as f64).collect(),
            Column::Float64(v) => v.clone(),
            Column::String(_) => {
                return Err(DbError::new(format!(
                    "Illegal type {} of argument for numeric operation",
                    self.dtype().name()
                )))
            }
        };
        Ok(out)
    }

    /// Exact integer view for any integer column. Floats and strings are
    /// reported as `None`.
    pub fn to_i128_vec(&self) -> Option<Vec<i128>> {
        let out = match self {
            Column::UInt8(v) => v.iter().map(|x| *x as i128).collect(),
            Column::UInt16(v) => v.iter().map(|x| *x as i128).collect(),
            Column::UInt32(v) => v.iter().map(|x| *x as i128).collect(),
            Column::UInt64(v) => v.iter().map(|x| *x as i128).collect(),
            Column::Int8(v) => v.iter().map(|x| *x as i128).collect(),
            Column::Int16(v) => v.iter().map(|x| *x as i128).collect(),
            Column::Int32(v) => v.iter().map(|x| *x as i128).collect(),
            Column::Int64(v) => v.iter().map(|x| *x as i128).collect(),
            Column::Float32(_) | Column::Float64(_) | Column::String(_) => return None,
        };
        Some(out)
    }

    /// Row-wise comparison producing a `UInt8` column. Numeric columns compare
    /// numerically across widths/kinds; strings compare lexicographically.
    pub fn compare(&self, other: &Column, op: CmpOp) -> Result<Column> {
        if self.len() != other.len() {
            return Err(DbError::new("Column length mismatch in comparison"));
        }
        let n = self.len();
        let mut out: Vec<u8> = Vec::with_capacity(n);
        match (self, other) {
            (Column::String(a), Column::String(b)) => {
                for i in 0..n {
                    let (x, y) = (&a[i], &b[i]);
                    let r = match op {
                        CmpOp::Eq => x == y,
                        CmpOp::Ne => x != y,
                        CmpOp::Lt => x < y,
                        CmpOp::Le => x <= y,
                        CmpOp::Gt => x > y,
                        CmpOp::Ge => x >= y,
                    };
                    out.push(r as u8);
                }
            }
            (Column::String(_), _) | (_, Column::String(_)) => {
                return Err(DbError::new(format!(
                    "Cannot compare values of types {} and {}",
                    self.dtype().name(),
                    other.dtype().name()
                )))
            }
            _ => {
                if self.dtype().is_float() || other.dtype().is_float() {
                    let a = self.to_f64_vec()?;
                    let b = other.to_f64_vec()?;
                    for i in 0..n {
                        let (x, y) = (a[i], b[i]);
                        let r = match op {
                            CmpOp::Eq => x == y,
                            CmpOp::Ne => x != y,
                            CmpOp::Lt => x < y,
                            CmpOp::Le => x <= y,
                            CmpOp::Gt => x > y,
                            CmpOp::Ge => x >= y,
                        };
                        out.push(r as u8);
                    }
                } else {
                    let a = self.to_i128_vec().unwrap();
                    let b = other.to_i128_vec().unwrap();
                    for i in 0..n {
                        let (x, y) = (a[i], b[i]);
                        let r = match op {
                            CmpOp::Eq => x == y,
                            CmpOp::Ne => x != y,
                            CmpOp::Lt => x < y,
                            CmpOp::Le => x <= y,
                            CmpOp::Gt => x > y,
                            CmpOp::Ge => x >= y,
                        };
                        out.push(r as u8);
                    }
                }
            }
        }
        Ok(Column::UInt8(out))
    }

    /// Row-wise arithmetic with ClickHouse-flavoured result typing:
    /// - `/` always yields `Float64` (like ClickHouse, where `3 / 2 = 1.5`);
    /// - any float operand yields `Float64`;
    /// - otherwise signed integers yield `Int64` and unsigned ones `UInt64`;
    /// - integer overflow wraps (documented simplification).
    pub fn binary_arith(&self, op: ArithOp, other: &Column) -> Result<Column> {
        if self.len() != other.len() {
            return Err(DbError::new("Column length mismatch in arithmetic"));
        }
        let n = self.len();
        if op == ArithOp::Div || self.dtype().is_float() || other.dtype().is_float() {
            let a = self.to_f64_vec()?;
            let b = other.to_f64_vec()?;
            let mut out = Vec::with_capacity(n);
            for i in 0..n {
                let (x, y) = (a[i], b[i]);
                out.push(match op {
                    ArithOp::Add => x + y,
                    ArithOp::Sub => x - y,
                    ArithOp::Mul => x * y,
                    ArithOp::Div => x / y,
                    ArithOp::Mod => x % y,
                });
            }
            return Ok(Column::Float64(out));
        }
        let signed = self.is_signed_kind() || other.is_signed_kind();
        let a = self.to_i128_vec().unwrap();
        let b = other.to_i128_vec().unwrap();
        if op == ArithOp::Mod && b.iter().any(|y| *y == 0) {
            return Err(DbError::new("Division by zero"));
        }
        if signed {
            let mut out = Vec::with_capacity(n);
            for i in 0..n {
                let (x, y) = (a[i] as i64, b[i] as i64);
                out.push(match op {
                    ArithOp::Add => x.wrapping_add(y),
                    ArithOp::Sub => x.wrapping_sub(y),
                    ArithOp::Mul => x.wrapping_mul(y),
                    ArithOp::Div | ArithOp::Mod => x.wrapping_rem(y),
                });
            }
            Ok(Column::Int64(out))
        } else {
            let mut out = Vec::with_capacity(n);
            for i in 0..n {
                let (x, y) = (a[i] as u64, b[i] as u64);
                out.push(match op {
                    ArithOp::Add => x.wrapping_add(y),
                    ArithOp::Sub => x.wrapping_sub(y),
                    ArithOp::Mul => x.wrapping_mul(y),
                    ArithOp::Div | ArithOp::Mod => x % y,
                });
            }
            Ok(Column::UInt64(out))
        }
    }

    /// Unary minus: signed result (`Int64`) for integers, `Float64` for floats.
    pub fn neg(&self) -> Result<Column> {
        match self {
            Column::String(_) => Err(DbError::new(format!(
                "Illegal type {} of argument for unary minus",
                self.dtype().name()
            ))),
            c if c.dtype().is_float() => {
                let v = c.to_f64_vec()?;
                Ok(Column::Float64(v.iter().map(|x| -*x).collect()))
            }
            c => {
                let v = c.to_i128_vec().unwrap();
                Ok(Column::Int64(
                    v.iter().map(|x| (*x as i64).wrapping_neg()).collect(),
                ))
            }
        }
    }

    pub fn not(&self) -> Result<Column> {
        let mask = self.truthy()?;
        Ok(Column::UInt8(
            mask.iter().map(|b| (!b) as u8).collect(),
        ))
    }

    /// Per-column minimum and maximum (used for part-level pruning stats).
    pub fn min_max(&self) -> Option<(Value, Value)> {
        if self.is_empty() {
            return None;
        }
        let mut min = self.get(0);
        let mut max = min.clone();
        for i in 1..self.len() {
            let v = self.get(i);
            if compare_values(&v, &min) == Ordering::Less {
                min = v.clone();
            }
            if compare_values(&v, &max) == Ordering::Greater {
                max = v;
            }
        }
        Some((min, max))
    }

    pub fn key_values(&self) -> Vec<KeyValue> {
        (0..self.len())
            .map(|i| KeyValue::from_value(&self.get(i)))
            .collect()
    }

    /// Picks `then_col[i]` where `mask[i]` is true, otherwise `else_col[i]`.
    /// Both branches are unified to a common type first (`if` function).
    pub fn choose(mask: &[bool], then_col: &Column, else_col: &Column) -> Result<Column> {
        let dtype = common_type(then_col.dtype(), else_col.dtype())?;
        let a = then_col.cast(dtype)?;
        let b = else_col.cast(dtype)?;
        let mut out = Column::empty(dtype);
        for (i, take_then) in mask.iter().enumerate() {
            let v = if *take_then { a.get(i) } else { b.get(i) };
            out.push_repr(&v)?;
        }
        Ok(out)
    }
}

/// Common type of two column types, following the numeric promotion rules
/// used by arithmetic: equal types stay unchanged; two numerics promote to
/// `Float64` (any float), `Int64` (any signed) or `UInt64`.
pub fn common_type(a: DataType, b: DataType) -> Result<DataType> {
    if a == b {
        return Ok(a);
    }
    if a.is_numeric() && b.is_numeric() {
        if a.is_float() || b.is_float() {
            Ok(DataType::Float64)
        } else if a.is_signed_int() || b.is_signed_int() {
            Ok(DataType::Int64)
        } else {
            Ok(DataType::UInt64)
        }
    } else {
        Err(DbError::new(format!(
            "Cannot unify types {} and {}",
            a.name(),
            b.name()
        )))
    }
}
