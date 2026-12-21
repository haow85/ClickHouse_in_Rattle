//! Hash aggregation: ClickHouse-style GROUP BY with aggregate function states.

use std::collections::{HashMap, HashSet};

use crate::block::Block;
use crate::column::Column;
use crate::error::{DbError, Result};
use crate::eval::eval_expr;
use crate::sql::ast::Expr;
use crate::types::{compare_values, DataType, KeyValue, Value};

/// Internal column-name prefixes used in the post-aggregation block.
pub const KEY_PREFIX: &str = "__chrt_key";
pub const AGG_PREFIX: &str = "__chrt_agg";

pub fn key_name(index: usize) -> String {
    format!("{}{}", KEY_PREFIX, index)
}

pub fn agg_name(index: usize) -> String {
    format!("{}{}", AGG_PREFIX, index)
}

/// Lowercase canonical name of an aggregate function.
pub fn canonical_aggregate(name: &str) -> String {
    name.to_ascii_lowercase()
}

/// Output type of an aggregate given its argument types.
pub fn aggregate_output_type(func: &str, arg_types: &[DataType]) -> Result<DataType> {
    match canonical_aggregate(func).as_str() {
        "count" | "uniq" | "uniqexact" => Ok(DataType::UInt64),
        "sum" => {
            let t = arg_types[0];
            if t.is_float() {
                Ok(DataType::Float64)
            } else if t.is_signed_int() {
                Ok(DataType::Int64)
            } else {
                Ok(DataType::UInt64)
            }
        }
        "avg" => Ok(DataType::Float64),
        "min" | "max" | "any" | "anylast" => Ok(arg_types[0]),
        other => Err(DbError::new(format!(
            "Unknown aggregate function '{}'",
            other
        ))),
    }
}

/// One aggregate call in a query (already validated and typed).
#[derive(Clone, Debug)]
pub struct AggSpec {
    /// Lowercase function name.
    pub func: String,
    /// Argument expression; `None` only for `count()` / `count(*)`.
    pub arg: Option<Expr>,
    pub output_type: DataType,
}

/// Running state of one aggregate for one group.
#[derive(Clone, Debug)]
pub enum AggState {
    Count(u64),
    Uniq(HashSet<KeyValue>),
    SumSigned(i64),
    SumUnsigned(u64),
    SumFloat(f64),
    Avg { sum: f64, count: u64 },
    Extremum { best: Option<Value>, want_max: bool },
    Any { first: Option<Value> },
    AnyLast { last: Option<Value> },
}

impl AggState {
    pub fn new(spec: &AggSpec) -> AggState {
        match spec.func.as_str() {
            "count" => AggState::Count(0),
            "uniq" | "uniqexact" => AggState::Uniq(HashSet::new()),
            "sum" => match spec.output_type {
                DataType::Float64 => AggState::SumFloat(0.0),
                DataType::Int64 => AggState::SumSigned(0),
                _ => AggState::SumUnsigned(0),
            },
            "avg" => AggState::Avg { sum: 0.0, count: 0 },
            "min" => AggState::Extremum {
                best: None,
                want_max: false,
            },
            "max" => AggState::Extremum {
                best: None,
                want_max: true,
            },
            "any" => AggState::Any { first: None },
            "anylast" => AggState::AnyLast { last: None },
            // Unknown aggregates are rejected during planning.
            _ => AggState::Count(0),
        }
    }

    pub fn update(&mut self, value: Option<&Value>) {
        match self {
            AggState::Count(n) => *n += 1,
            AggState::Uniq(set) => {
                if let Some(v) = value {
                    set.insert(KeyValue::from_value(v));
                }
            }
            AggState::SumSigned(acc) => {
                if let Some(v) = value {
                    match v {
                        Value::Int(i) => *acc = acc.wrapping_add(*i),
                        Value::UInt(u) => *acc = acc.wrapping_add(*u as i64),
                        Value::Float(f) => *acc = acc.wrapping_add(*f as i64),
                        Value::Str(_) => {}
                    }
                }
            }
            AggState::SumUnsigned(acc) => {
                if let Some(v) = value {
                    match v {
                        Value::UInt(u) => *acc = acc.wrapping_add(*u),
                        Value::Int(i) => *acc = acc.wrapping_add(*i as u64),
                        Value::Float(f) => *acc = acc.wrapping_add(*f as u64),
                        Value::Str(_) => {}
                    }
                }
            }
            AggState::SumFloat(acc) => {
                if let Some(v) = value {
                    if let Some(f) = v.to_f64() {
                        *acc += f;
                    }
                }
            }
            AggState::Avg { sum, count } => {
                if let Some(v) = value {
                    if let Some(f) = v.to_f64() {
                        *sum += f;
                        *count += 1;
                    }
                }
            }
            AggState::Extremum { best, want_max } => {
                if let Some(v) = value {
                    match best {
                        None => *best = Some(v.clone()),
                        Some(current) => {
                            let ord = compare_values(v, current);
                            let replace = if *want_max {
                                ord == std::cmp::Ordering::Greater
                            } else {
                                ord == std::cmp::Ordering::Less
                            };
                            if replace {
                                *current = v.clone();
                            }
                        }
                    }
                }
            }
            AggState::Any { first } => {
                if let Some(v) = value {
                    if first.is_none() {
                        *first = Some(v.clone());
                    }
                }
            }
            AggState::AnyLast { last } => {
                if let Some(v) = value {
                    *last = Some(v.clone());
                }
            }
        }
    }

    pub fn finalize(self, output_type: DataType) -> Value {
        match self {
            AggState::Count(n) => Value::UInt(n),
            AggState::Uniq(set) => Value::UInt(set.len() as u64),
            AggState::SumSigned(i) => Value::Int(i),
            AggState::SumUnsigned(u) => Value::UInt(u),
            AggState::SumFloat(f) => Value::Float(f),
            AggState::Avg { sum, count } => {
                if count == 0 {
                    Value::Float(f64::NAN)
                } else {
                    Value::Float(sum / count as f64)
                }
            }
            AggState::Extremum { best, .. } => {
                best.unwrap_or_else(|| output_type.default_value())
            }
            AggState::Any { first } => first.unwrap_or_else(|| output_type.default_value()),
            AggState::AnyLast { last } => last.unwrap_or_else(|| output_type.default_value()),
        }
    }
}

/// Hash-based GROUP BY aggregator. Groups are emitted in first-seen order,
/// which keeps results deterministic for demos and tests.
pub struct Aggregator {
    specs: Vec<AggSpec>,
    group_exprs: Vec<Expr>,
    group_types: Vec<DataType>,
    map: HashMap<Vec<KeyValue>, usize>,
    key_cols: Vec<Vec<Value>>,
    states: Vec<Vec<AggState>>,
}

impl Aggregator {
    pub fn new(specs: Vec<AggSpec>, group_exprs: Vec<Expr>, group_types: Vec<DataType>) -> Aggregator {
        let mut agg = Aggregator {
            specs,
            group_exprs,
            group_types,
            map: HashMap::new(),
            key_cols: Vec::new(),
            states: Vec::new(),
        };
        agg.key_cols = vec![Vec::new(); agg.group_exprs.len()];
        if agg.group_exprs.is_empty() {
            // Global aggregation always has exactly one group, even when the
            // input is empty (count() = 0, sum() = 0, avg() = nan).
            agg.states
                .push(agg.specs.iter().map(AggState::new).collect());
        }
        agg
    }

    pub fn consume(&mut self, block: &Block) -> Result<()> {
        if block.num_rows == 0 {
            return Ok(());
        }
        let n = block.num_rows;
        let mut arg_cols: Vec<Option<Column>> = Vec::with_capacity(self.specs.len());
        for spec in &self.specs {
            match &spec.arg {
                Some(expr) => arg_cols.push(Some(eval_expr(expr, block)?)),
                None => arg_cols.push(None),
            }
        }

        if self.group_exprs.is_empty() {
            for row in 0..n {
                for (j, _spec) in self.specs.iter().enumerate() {
                    let value = arg_cols[j].as_ref().map(|c| c.get(row));
                    self.states[0][j].update(value.as_ref());
                }
            }
            return Ok(());
        }

        let mut key_columns: Vec<Column> = Vec::with_capacity(self.group_exprs.len());
        for expr in &self.group_exprs {
            key_columns.push(eval_expr(expr, block)?);
        }
        for row in 0..n {
            let mut key: Vec<KeyValue> = Vec::with_capacity(key_columns.len());
            for col in &key_columns {
                key.push(KeyValue::from_value(&col.get(row)));
            }
            let gid = match self.map.get(&key) {
                Some(&gid) => gid,
                None => {
                    let gid = self.states.len();
                    self.map.insert(key, gid);
                    for (k, col) in key_columns.iter().enumerate() {
                        self.key_cols[k].push(col.get(row));
                    }
                    self.states
                        .push(self.specs.iter().map(AggState::new).collect());
                    gid
                }
            };
            for (j, _spec) in self.specs.iter().enumerate() {
                let value = arg_cols[j].as_ref().map(|c| c.get(row));
                self.states[gid][j].update(value.as_ref());
            }
        }
        Ok(())
    }

    /// Finalises all groups into a block with columns named
    /// `__chrt_key0..` followed by `__chrt_agg0..`.
    pub fn finish(self) -> Result<Block> {
        let groups = self.states.len();
        let specs = self.specs;
        let mut names: Vec<String> = Vec::with_capacity(self.group_types.len() + specs.len());
        let mut columns: Vec<Column> = Vec::with_capacity(self.group_types.len() + specs.len());

        for (k, dtype) in self.group_types.iter().enumerate() {
            names.push(key_name(k));
            columns.push(Column::from_values(*dtype, &self.key_cols[k])?);
        }

        let mut agg_values: Vec<Vec<Value>> =
            (0..specs.len()).map(|_| Vec::with_capacity(groups)).collect();
        for states_for_group in self.states {
            for (j, state) in states_for_group.into_iter().enumerate() {
                agg_values[j].push(state.finalize(specs[j].output_type));
            }
        }
        for (j, spec) in specs.iter().enumerate() {
            names.push(agg_name(j));
            columns.push(Column::from_values(spec.output_type, &agg_values[j])?);
        }

        if columns.is_empty() {
            // Cannot happen for a valid aggregate plan, but keep the invariant.
            return Ok(Block::empty_with_rows(groups));
        }
        Block::from_columns(names, columns)
    }
}
