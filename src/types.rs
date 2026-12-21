//! ClickHouse-style data types, scalar values and the canonical key form used
//! for grouping, DISTINCT and hash joins.

use std::cmp::Ordering;

use crate::error::{DbError, Result};

/// Column data types supported by ClickHouseRT.
///
/// Missing compared with ClickHouse: Nullable, Array, Tuple, Map, Decimal,
/// FixedString, LowCardinality, Date/DateTime, Enum, UUID, IPv4/IPv6.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum DataType {
    UInt8,
    UInt16,
    UInt32,
    UInt64,
    Int8,
    Int16,
    Int32,
    Int64,
    Float32,
    Float64,
    String,
}

impl DataType {
    pub fn parse(name: &str) -> Result<DataType> {
        let dt = match name.to_ascii_lowercase().as_str() {
            "uint8" => DataType::UInt8,
            "uint16" => DataType::UInt16,
            "uint32" => DataType::UInt32,
            "uint64" => DataType::UInt64,
            "int8" => DataType::Int8,
            "int16" => DataType::Int16,
            "int32" => DataType::Int32,
            "int64" => DataType::Int64,
            "float32" => DataType::Float32,
            "float64" => DataType::Float64,
            "string" => DataType::String,
            _ => {
                return Err(DbError::new(format!(
                    "Unsupported data type '{}'",
                    name
                )))
            }
        };
        Ok(dt)
    }

    pub fn name(self) -> &'static str {
        match self {
            DataType::UInt8 => "UInt8",
            DataType::UInt16 => "UInt16",
            DataType::UInt32 => "UInt32",
            DataType::UInt64 => "UInt64",
            DataType::Int8 => "Int8",
            DataType::Int16 => "Int16",
            DataType::Int32 => "Int32",
            DataType::Int64 => "Int64",
            DataType::Float32 => "Float32",
            DataType::Float64 => "Float64",
            DataType::String => "String",
        }
    }

    pub fn is_numeric(self) -> bool {
        !matches!(self, DataType::String)
    }

    pub fn is_float(self) -> bool {
        matches!(self, DataType::Float32 | DataType::Float64)
    }

    pub fn is_integer(self) -> bool {
        self.is_numeric() && !self.is_float()
    }

    pub fn is_unsigned(self) -> bool {
        matches!(
            self,
            DataType::UInt8 | DataType::UInt16 | DataType::UInt32 | DataType::UInt64
        )
    }

    pub fn is_signed_int(self) -> bool {
        matches!(
            self,
            DataType::Int8 | DataType::Int16 | DataType::Int32 | DataType::Int64
        )
    }

    /// Inclusive bounds for integer types.
    pub fn int_bounds(self) -> (i128, i128) {
        match self {
            DataType::UInt8 => (0, u8::MAX as i128),
            DataType::UInt16 => (0, u16::MAX as i128),
            DataType::UInt32 => (0, u32::MAX as i128),
            DataType::UInt64 => (0, u64::MAX as i128),
            DataType::Int8 => (i8::MIN as i128, i8::MAX as i128),
            DataType::Int16 => (i16::MIN as i128, i16::MAX as i128),
            DataType::Int32 => (i32::MIN as i128, i32::MAX as i128),
            DataType::Int64 => (i64::MIN as i128, i64::MAX as i128),
            DataType::Float32 | DataType::Float64 | DataType::String => {
                (i128::MIN, i128::MAX)
            }
        }
    }

    /// ClickHouse's default value for a non-Nullable column of this type.
    pub fn default_value(self) -> Value {
        match self {
            DataType::String => Value::Str(String::new()),
            DataType::Float32 | DataType::Float64 => Value::Float(0.0),
            DataType::UInt8
            | DataType::UInt16
            | DataType::UInt32
            | DataType::UInt64 => Value::UInt(0),
            DataType::Int8 | DataType::Int16 | DataType::Int32 | DataType::Int64 => {
                Value::Int(0)
            }
        }
    }
}

/// A single scalar value. Every `Value` variant maps onto one or more
/// [`DataType`]s; a value produced from a typed column always uses the variant
/// that matches the column kind (`UInt` for unsigned integers, `Int` for
/// signed integers, `Float` for floats, `Str` for strings).
#[derive(Clone, Debug)]
pub enum Value {
    UInt(u64),
    Int(i64),
    Float(f64),
    Str(String),
}

impl PartialEq for Value {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Value::UInt(a), Value::UInt(b)) => a == b,
            (Value::Int(a), Value::Int(b)) => a == b,
            (Value::Float(a), Value::Float(b)) => a == b || (a.is_nan() && b.is_nan()),
            (Value::Str(a), Value::Str(b)) => a == b,
            _ => false,
        }
    }
}

impl Value {
    /// The simplest type this value belongs to. Numeric literals become
    /// `Int64`/`UInt64`/`Float64` at evaluation time.
    pub fn natural_dtype(&self) -> DataType {
        match self {
            Value::UInt(_) => DataType::UInt64,
            Value::Int(_) => DataType::Int64,
            Value::Float(_) => DataType::Float64,
            Value::Str(_) => DataType::String,
        }
    }

    pub fn to_f64(&self) -> Option<f64> {
        match self {
            Value::UInt(v) => Some(*v as f64),
            Value::Int(v) => Some(*v as f64),
            Value::Float(v) => Some(*v),
            Value::Str(_) => None,
        }
    }

    /// Exact integer view for `UInt`/`Int` values.
    pub fn to_i128(&self) -> Option<i128> {
        match self {
            Value::UInt(v) => Some(*v as i128),
            Value::Int(v) => Some(*v as i128),
            Value::Float(_) | Value::Str(_) => None,
        }
    }

    /// Textual form without a column type (used for casts to String and error
    /// messages).
    pub fn to_plain_string(&self) -> String {
        match self {
            Value::UInt(v) => v.to_string(),
            Value::Int(v) => v.to_string(),
            Value::Float(v) => format_float(*v, false),
            Value::Str(v) => v.clone(),
        }
    }

    /// Textual form rendered for a result column of type `dtype` (used by the
    /// pretty printer).
    pub fn display_for(&self, dtype: DataType) -> String {
        match self {
            Value::Float(v) => format_float(*v, dtype == DataType::Float32),
            other => other.to_plain_string(),
        }
    }

    /// Casts a value to `dtype` following ClickHouse's permissive conversions.
    ///
    /// Simplifications: float-to-integer casts truncate toward zero, numeric
    /// strings are accepted for numeric targets, and out-of-range integers are
    /// rejected with an error instead of wrapping.
    pub fn cast_to(&self, dtype: DataType) -> Result<Value> {
        let fail = || {
            DbError::new(format!(
                "Cannot convert value '{}' to type {}",
                self.to_plain_string(),
                dtype.name()
            ))
        };
        match dtype {
            DataType::String => Ok(Value::Str(self.to_plain_string())),
            DataType::Float32 | DataType::Float64 => {
                let f = match self {
                    Value::UInt(v) => *v as f64,
                    Value::Int(v) => *v as f64,
                    Value::Float(v) => *v,
                    Value::Str(s) => s
                        .trim()
                        .parse::<f64>()
                        .map_err(|_| fail())?,
                };
                if dtype == DataType::Float32 {
                    Ok(Value::Float(f as f32 as f64))
                } else {
                    Ok(Value::Float(f))
                }
            }
            _ => {
                let v: i128 = match self {
                    Value::UInt(u) => *u as i128,
                    Value::Int(i) => *i as i128,
                    Value::Float(f) => {
                        if !f.is_finite() {
                            return Err(fail());
                        }
                        *f as i128
                    }
                    Value::Str(s) => {
                        let t = s.trim();
                        if let Ok(i) = t.parse::<i128>() {
                            i
                        } else if let Ok(f) = t.parse::<f64>() {
                            if !f.is_finite() {
                                return Err(fail());
                            }
                            f as i128
                        } else {
                            return Err(fail());
                        }
                    }
                };
                let (min, max) = dtype.int_bounds();
                if v < min || v > max {
                    return Err(fail());
                }
                if dtype.is_signed_int() {
                    Ok(Value::Int(v as i64))
                } else {
                    Ok(Value::UInt(v as u64))
                }
            }
        }
    }
}

/// Formats a float the way ClickHouse renders result cells: `nan`, `inf`,
/// `-inf`, and the shortest round-trip decimal form otherwise.
pub fn format_float(value: f64, single_precision: bool) -> String {
    if value.is_nan() {
        return "nan".to_string();
    }
    if value.is_infinite() {
        return if value > 0.0 {
            "inf".to_string()
        } else {
            "-inf".to_string()
        };
    }
    if single_precision {
        format!("{}", value as f32)
    } else {
        format!("{}", value)
    }
}

fn cmp_f64(a: f64, b: f64) -> Ordering {
    match (a.is_nan(), b.is_nan()) {
        (true, true) => Ordering::Equal,
        (true, false) => Ordering::Greater,
        (false, true) => Ordering::Less,
        (false, false) => a.partial_cmp(&b).unwrap_or(Ordering::Equal),
    }
}

/// Total ordering over scalar values. Numeric variants compare numerically
/// across integer/float kinds; NaN sorts after every other number.
pub fn compare_values(a: &Value, b: &Value) -> Ordering {
    match (a, b) {
        (Value::Str(x), Value::Str(y)) => x.cmp(y),
        (Value::UInt(x), Value::UInt(y)) => x.cmp(y),
        (Value::Int(x), Value::Int(y)) => x.cmp(y),
        (Value::UInt(x), Value::Int(y)) => (*x as i128).cmp(&(*y as i128)),
        (Value::Int(x), Value::UInt(y)) => (*x as i128).cmp(&(*y as i128)),
        (Value::Float(x), Value::Float(y)) => cmp_f64(*x, *y),
        (Value::Float(x), Value::UInt(y)) => cmp_f64(*x, *y as f64),
        (Value::Float(x), Value::Int(y)) => cmp_f64(*x, *y as f64),
        (Value::UInt(x), Value::Float(y)) => cmp_f64(*x as f64, *y),
        (Value::Int(x), Value::Float(y)) => cmp_f64(*x as f64, *y),
        (Value::Str(_), _) => Ordering::Greater,
        (_, Value::Str(_)) => Ordering::Less,
    }
}

/// Canonical hashable key for a scalar value.
///
/// All integers are normalised to `i128` so that `UInt8(7)` and `Int64(7)`
/// hash and compare equal (needed when a hash-join key has different integer
/// widths on the two sides). Floats hash by canonicalised bits: `-0.0` collapses
/// onto `0.0` and every NaN onto one canonical bit pattern.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum KeyValue {
    Int(i128),
    Float(u64),
    Str(String),
}

impl KeyValue {
    pub fn from_value(v: &Value) -> KeyValue {
        match v {
            Value::UInt(x) => KeyValue::Int(*x as i128),
            Value::Int(x) => KeyValue::Int(*x as i128),
            Value::Float(x) => {
                let normalised = if x.is_nan() {
                    f64::NAN
                } else if *x == 0.0 {
                    0.0
                } else {
                    *x
                };
                KeyValue::Float(normalised.to_bits())
            }
            Value::Str(s) => KeyValue::Str(s.clone()),
        }
    }
}
