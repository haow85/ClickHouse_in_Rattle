//! Scalar SQL functions (vectorised over columns) and aggregate metadata.

use crate::column::{common_type, Column};
use crate::error::{DbError, Result};
use crate::types::DataType;

/// Aggregate function names recognised by the planner (case-insensitive).
pub fn is_aggregate(name: &str) -> bool {
    matches!(
        name.to_ascii_lowercase().as_str(),
        "count" | "sum" | "avg" | "min" | "max" | "uniq" | "uniqexact" | "any" | "anylast"
    )
}

/// Returns the target type when `name` is a `to<Type>` cast function.
fn cast_target(name: &str) -> Option<DataType> {
    let lower = name.to_ascii_lowercase();
    let rest = lower.strip_prefix("to")?;
    DataType::parse(rest).ok()
}

fn check_arity(name: &str, args: &[DataType], min: usize, max: usize) -> Result<()> {
    if args.len() < min || args.len() > max {
        let expected = if min == max {
            format!("{}", min)
        } else {
            format!("{} to {}", min, max)
        };
        return Err(DbError::new(format!(
            "Function {} expects {} argument(s), got {}",
            name,
            expected,
            args.len()
        )));
    }
    Ok(())
}

fn require_numeric(fn_name: &str, arg: usize, dtype: DataType) -> Result<()> {
    if !dtype.is_numeric() {
        return Err(DbError::new(format!(
            "Function {}: argument {} must be numeric, got {}",
            fn_name,
            arg + 1,
            dtype.name()
        )));
    }
    Ok(())
}

fn require_string(fn_name: &str, arg: usize, dtype: DataType) -> Result<()> {
    if dtype != DataType::String {
        return Err(DbError::new(format!(
            "Function {}: argument {} must be String, got {}",
            fn_name,
            arg + 1,
            dtype.name()
        )));
    }
    Ok(())
}

/// Static result type of a scalar function call.
pub fn infer_scalar_type(name: &str, args: &[DataType]) -> Result<DataType> {
    let lower = name.to_ascii_lowercase();
    if let Some(dt) = cast_target(&lower) {
        check_arity(name, args, 1, 1)?;
        return Ok(dt);
    }
    match lower.as_str() {
        "length" | "lengthutf8" => {
            check_arity(name, args, 1, 1)?;
            require_string(name, 0, args[0])?;
            Ok(DataType::UInt64)
        }
        "lower" | "upper" => {
            check_arity(name, args, 1, 1)?;
            require_string(name, 0, args[0])?;
            Ok(DataType::String)
        }
        "concat" => {
            if args.is_empty() {
                return Err(DbError::new("Function concat expects at least 1 argument"));
            }
            for (i, t) in args.iter().enumerate() {
                require_string(name, i, *t)?;
            }
            Ok(DataType::String)
        }
        "substring" => {
            check_arity(name, args, 2, 3)?;
            require_string(name, 0, args[0])?;
            require_numeric(name, 1, args[1])?;
            if args.len() == 3 {
                require_numeric(name, 2, args[2])?;
            }
            Ok(DataType::String)
        }
        "position" => {
            check_arity(name, args, 2, 2)?;
            require_string(name, 0, args[0])?;
            require_string(name, 1, args[1])?;
            Ok(DataType::UInt64)
        }
        "startswith" | "endswith" | "like" => {
            check_arity(name, args, 2, 2)?;
            require_string(name, 0, args[0])?;
            require_string(name, 1, args[1])?;
            Ok(DataType::UInt8)
        }
        "if" => {
            check_arity(name, args, 3, 3)?;
            require_numeric(name, 0, args[0])?;
            common_type(args[1], args[2])
        }
        "abs" => {
            check_arity(name, args, 1, 1)?;
            require_numeric(name, 0, args[0])?;
            let t = args[0];
            if t.is_float() {
                Ok(DataType::Float64)
            } else if t.is_signed_int() {
                Ok(DataType::Int64)
            } else {
                Ok(DataType::UInt64)
            }
        }
        "round" => {
            check_arity(name, args, 1, 2)?;
            require_numeric(name, 0, args[0])?;
            if args.len() == 2 {
                require_numeric(name, 1, args[1])?;
            }
            Ok(DataType::Float64)
        }
        "floor" | "ceil" => {
            check_arity(name, args, 1, 1)?;
            require_numeric(name, 0, args[0])?;
            Ok(DataType::Float64)
        }
        "intdiv" | "modulo" => {
            check_arity(name, args, 2, 2)?;
            require_numeric(name, 0, args[0])?;
            require_numeric(name, 1, args[1])?;
            if args[0].is_float() || args[1].is_float() {
                return Err(DbError::new(format!(
                    "Function {} requires integer arguments, got {} and {}",
                    name,
                    args[0].name(),
                    args[1].name()
                )));
            }
            if args[0].is_signed_int() || args[1].is_signed_int() {
                Ok(DataType::Int64)
            } else {
                Ok(DataType::UInt64)
            }
        }
        _ => Err(DbError::new(format!("Unknown function '{}'", name))),
    }
}

fn want_string<'a>(name: &str, col: &'a Column, pos: usize) -> Result<&'a Vec<String>> {
    match col {
        Column::String(v) => Ok(v),
        other => Err(DbError::new(format!(
            "Function {}: argument {} must be String, got {}",
            name,
            pos + 1,
            other.dtype().name()
        ))),
    }
}

fn want_ints(name: &str, col: &Column, pos: usize) -> Result<Vec<i128>> {
    if col.dtype().is_float() {
        return Err(DbError::new(format!(
            "Function {} requires integer arguments, argument {} is {}",
            name,
            pos + 1,
            col.dtype().name()
        )));
    }
    col.to_i128_vec().ok_or_else(|| {
        DbError::new(format!(
            "Function {}: argument {} must be an integer, got {}",
            name,
            pos + 1,
            col.dtype().name()
        ))
    })
}

/// SQL `LIKE` pattern matching: `%` matches any run of characters, `_` matches
/// exactly one character. (No backslash escaping.)
pub fn like_match(text: &str, pattern: &str) -> bool {
    let t: Vec<char> = text.chars().collect();
    let p: Vec<char> = pattern.chars().collect();
    let mut ti = 0usize;
    let mut pi = 0usize;
    let mut star: Option<usize> = None;
    let mut mark = 0usize;
    while ti < t.len() {
        if pi < p.len() && (p[pi] == '_' || p[pi] == t[ti]) {
            ti += 1;
            pi += 1;
        } else if pi < p.len() && p[pi] == '%' {
            star = Some(pi);
            mark = ti;
            pi += 1;
        } else if let Some(s) = star {
            pi = s + 1;
            mark += 1;
            ti = mark;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '%' {
        pi += 1;
    }
    pi == p.len()
}

fn find_chars(hay: &[char], needle: &[char]) -> Option<usize> {
    if needle.is_empty() {
        return Some(0);
    }
    if needle.len() > hay.len() {
        return None;
    }
    (0..=hay.len() - needle.len()).find(|&i| &hay[i..i + needle.len()] == needle)
}

/// Evaluates a scalar function over equal-length argument columns. `rows` is
/// the number of rows in the current block (needed for zero-argument forms
/// and for blocks with no columns).
pub fn eval_scalar(name: &str, args: &[Column], rows: usize) -> Result<Column> {
    let lower = name.to_ascii_lowercase();
    if let Some(dt) = cast_target(&lower) {
        if args.len() != 1 {
            return Err(DbError::new(format!(
                "Function {} expects 1 argument, got {}",
                name,
                args.len()
            )));
        }
        return args[0].cast(dt);
    }
    for (i, a) in args.iter().enumerate() {
        if a.len() != rows {
            return Err(DbError::new(format!(
                "Function {}: argument {} has {} rows, expected {}",
                name,
                i + 1,
                a.len(),
                rows
            )));
        }
    }
    match lower.as_str() {
        "length" => {
            let s = want_string(name, &args[0], 0)?;
            Ok(Column::UInt64(s.iter().map(|x| x.len() as u64).collect()))
        }
        "lengthutf8" => {
            let s = want_string(name, &args[0], 0)?;
            Ok(Column::UInt64(
                s.iter().map(|x| x.chars().count() as u64).collect(),
            ))
        }
        "lower" => {
            let s = want_string(name, &args[0], 0)?;
            Ok(Column::String(s.iter().map(|x| x.to_lowercase()).collect()))
        }
        "upper" => {
            let s = want_string(name, &args[0], 0)?;
            Ok(Column::String(s.iter().map(|x| x.to_uppercase()).collect()))
        }
        "concat" => {
            let mut parts: Vec<&Vec<String>> = Vec::with_capacity(args.len());
            for (i, a) in args.iter().enumerate() {
                parts.push(want_string(name, a, i)?);
            }
            let mut out = Vec::with_capacity(rows);
            for r in 0..rows {
                let mut s = String::new();
                for p in &parts {
                    s.push_str(&p[r]);
                }
                out.push(s);
            }
            Ok(Column::String(out))
        }
        "substring" => {
            let s = want_string(name, &args[0], 0)?;
            let offs = want_ints(name, &args[1], 1)?;
            let lens = if args.len() == 3 {
                Some(want_ints(name, &args[2], 2)?)
            } else {
                None
            };
            let mut out = Vec::with_capacity(rows);
            for r in 0..rows {
                let chars: Vec<char> = s[r].chars().collect();
                let n = chars.len() as i128;
                let mut start = offs[r];
                if start > 0 {
                    start -= 1;
                } else if start < 0 {
                    start = n + start;
                } else {
                    start = 0;
                }
                let start_idx = start.clamp(0, n) as usize;
                let take = match &lens {
                    Some(lv) => {
                        let l = lv[r];
                        if l <= 0 {
                            0
                        } else {
                            l.min(n - start_idx as i128) as usize
                        }
                    }
                    None => n as usize - start_idx,
                };
                out.push(chars[start_idx..start_idx + take].iter().collect());
            }
            Ok(Column::String(out))
        }
        "position" => {
            let hay = want_string(name, &args[0], 0)?;
            let needle = want_string(name, &args[1], 1)?;
            let mut out = Vec::with_capacity(rows);
            for r in 0..rows {
                let h: Vec<char> = hay[r].chars().collect();
                let n: Vec<char> = needle[r].chars().collect();
                let pos = match find_chars(&h, &n) {
                    Some(i) => (i + 1) as u64,
                    None => 0,
                };
                out.push(pos);
            }
            Ok(Column::UInt64(out))
        }
        "startswith" | "endswith" => {
            let s = want_string(name, &args[0], 0)?;
            let p = want_string(name, &args[1], 1)?;
            let is_start = lower == "startswith";
            Ok(Column::UInt8(
                (0..rows)
                    .map(|r| {
                        if is_start {
                            s[r].starts_with(&p[r]) as u8
                        } else {
                            s[r].ends_with(&p[r]) as u8
                        }
                    })
                    .collect(),
            ))
        }
        "like" => {
            let s = want_string(name, &args[0], 0)?;
            let p = want_string(name, &args[1], 1)?;
            Ok(Column::UInt8(
                (0..rows)
                    .map(|r| like_match(&s[r], &p[r]) as u8)
                    .collect(),
            ))
        }
        "if" => {
            let mask = args[0].truthy()?;
            Column::choose(&mask, &args[1], &args[2])
        }
        "abs" => match &args[0] {
            Column::Float32(_) | Column::Float64(_) => {
                let v = args[0].to_f64_vec()?;
                Ok(Column::Float64(v.iter().map(|x| x.abs()).collect()))
            }
            c if c.dtype().is_signed_int() => {
                let v = c.to_i128_vec().unwrap();
                Ok(Column::Int64(
                    v.iter().map(|x| (*x as i64).wrapping_abs()).collect(),
                ))
            }
            c => {
                let v = c.to_i128_vec().unwrap();
                Ok(Column::UInt64(v.iter().map(|x| *x as u64).collect()))
            }
        },
        "round" => {
            let x = args[0].to_f64_vec()?;
            let digits: Vec<i128> = if args.len() == 2 {
                if args[1].dtype().is_float() {
                    return Err(DbError::new("Function round: second argument must be an integer"));
                }
                args[1].to_i128_vec().unwrap_or_else(|| vec![0; rows])
            } else {
                vec![0; rows]
            };
            let mut out = Vec::with_capacity(rows);
            for r in 0..rows {
                let d = digits[r].clamp(-300, 300) as i32;
                let factor = 10f64.powi(d);
                out.push((x[r] * factor).round() / factor);
            }
            Ok(Column::Float64(out))
        }
        "floor" => {
            let x = args[0].to_f64_vec()?;
            Ok(Column::Float64(x.iter().map(|v| v.floor()).collect()))
        }
        "ceil" => {
            let x = args[0].to_f64_vec()?;
            Ok(Column::Float64(x.iter().map(|v| v.ceil()).collect()))
        }
        "intdiv" | "modulo" => {
            let a = want_ints(name, &args[0], 0)?;
            let b = want_ints(name, &args[1], 1)?;
            if b.iter().any(|y| *y == 0) {
                return Err(DbError::new("Division by zero"));
            }
            let signed = args[0].dtype().is_signed_int() || args[1].dtype().is_signed_int();
            let is_div = lower == "intdiv";
            if signed {
                let mut out = Vec::with_capacity(rows);
                for r in 0..rows {
                    let x = a[r] as i64;
                    let y = b[r] as i64;
                    if is_div {
                        let q = x
                            .checked_div(y)
                            .ok_or_else(|| DbError::new("Division overflow"))?;
                        out.push(q);
                    } else {
                        out.push(x.wrapping_rem(y));
                    }
                }
                Ok(Column::Int64(out))
            } else {
                let mut out = Vec::with_capacity(rows);
                for r in 0..rows {
                    let x = a[r] as u64;
                    let y = b[r] as u64;
                    out.push(if is_div { x / y } else { x % y });
                }
                Ok(Column::UInt64(out))
            }
        }
        _ => Err(DbError::new(format!("Unknown function '{}'", name))),
    }
}
