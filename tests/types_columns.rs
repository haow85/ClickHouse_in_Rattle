//! Unit-style tests for types, columns, blocks, and the SQL lexer/parser.

use std::cmp::Ordering;
use std::collections::HashSet;

use clickhouse_rt::block::{find_column, Block, ColumnDef};
use clickhouse_rt::column::{common_type, Column};
use clickhouse_rt::sql::ast::*;
use clickhouse_rt::sql::lexer::{tokenize, Token};
use clickhouse_rt::sql::parse_statement;
use clickhouse_rt::types::{compare_values, DataType, KeyValue, Value};

#[test]
fn datatype_parse_and_names() {
    let all = [
        ("UInt8", DataType::UInt8),
        ("uint8", DataType::UInt8),
        ("UInt16", DataType::UInt16),
        ("UInt32", DataType::UInt32),
        ("UInt64", DataType::UInt64),
        ("Int8", DataType::Int8),
        ("Int16", DataType::Int16),
        ("Int32", DataType::Int32),
        ("Int64", DataType::Int64),
        ("Float32", DataType::Float32),
        ("Float64", DataType::Float64),
        ("String", DataType::String),
    ];
    for (name, dt) in all {
        assert_eq!(DataType::parse(name).unwrap(), dt);
        assert_eq!(DataType::parse(dt.name()).unwrap(), dt);
    }
    assert!(DataType::parse("Nullable").is_err());
    assert!(DataType::parse("Decimal").is_err());
    assert!(DataType::parse("").is_err());

    assert!(DataType::UInt8.is_numeric() && DataType::UInt8.is_unsigned() && !DataType::UInt8.is_signed_int());
    assert!(DataType::Int8.is_signed_int() && !DataType::Int8.is_unsigned());
    assert!(DataType::Float32.is_float() && DataType::Float32.is_numeric());
    assert!(!DataType::String.is_numeric() && !DataType::String.is_float());
    assert_eq!(DataType::UInt8.int_bounds(), (0, 255));
    assert_eq!(DataType::Int8.int_bounds(), (-128, 127));
    assert_eq!(DataType::Int64.int_bounds(), (i64::MIN as i128, i64::MAX as i128));
    assert_eq!(DataType::UInt64.default_value(), Value::UInt(0));
    assert_eq!(DataType::Int32.default_value(), Value::Int(0));
    assert_eq!(DataType::Float32.default_value(), Value::Float(0.0));
    assert_eq!(DataType::String.default_value(), Value::Str(String::new()));
    assert_eq!(DataType::Int64.name(), "Int64");
}

#[test]
fn value_casts() {
    assert_eq!(Value::UInt(255).cast_to(DataType::UInt8).unwrap(), Value::UInt(255));
    assert!(Value::UInt(256).cast_to(DataType::UInt8).is_err());
    assert!(Value::Int(-1).cast_to(DataType::UInt8).is_err());
    assert_eq!(Value::Int(-128).cast_to(DataType::Int8).unwrap(), Value::Int(-128));
    assert!(Value::Int(-129).cast_to(DataType::Int8).is_err());
    assert_eq!(Value::Float(2.9).cast_to(DataType::UInt8).unwrap(), Value::UInt(2));
    assert_eq!(Value::Float(-2.9).cast_to(DataType::Int32).unwrap(), Value::Int(-2));
    assert!(Value::Float(f64::NAN).cast_to(DataType::Int32).is_err());
    assert!(Value::Float(f64::INFINITY).cast_to(DataType::Int32).is_err());
    assert_eq!(Value::Str(" 12 ".into()).cast_to(DataType::UInt64).unwrap(), Value::UInt(12));
    assert_eq!(Value::Str("-5".into()).cast_to(DataType::Int32).unwrap(), Value::Int(-5));
    assert_eq!(Value::Str("2.5".into()).cast_to(DataType::Float64).unwrap(), Value::Float(2.5));
    assert!(Value::Str("abc".into()).cast_to(DataType::Float64).is_err());
    assert!(Value::Str("999".into()).cast_to(DataType::UInt8).is_err());

    assert_eq!(Value::UInt(5).cast_to(DataType::String).unwrap(), Value::Str("5".into()));
    assert_eq!(Value::Int(-3).cast_to(DataType::String).unwrap(), Value::Str("-3".into()));
    assert_eq!(Value::Float(3.5).cast_to(DataType::String).unwrap(), Value::Str("3.5".into()));
    assert_eq!(Value::Float(0.1).cast_to(DataType::Float32).unwrap(), Value::Float(0.1f32 as f64));
    assert_eq!(Value::Str("hi".into()).cast_to(DataType::String).unwrap(), Value::Str("hi".into()));

    // Display helpers
    assert_eq!(Value::Float(f64::NAN).display_for(DataType::Float64), "nan");
    assert_eq!(Value::Float(f64::INFINITY).display_for(DataType::Float64), "inf");
    assert_eq!(Value::Float(f64::NEG_INFINITY).display_for(DataType::Float64), "-inf");
    assert_eq!(Value::Float(1.0).display_for(DataType::Float64), "1");
    assert_eq!(Value::Str("x".into()).display_for(DataType::String), "x");
}

#[test]
fn value_ordering_and_equality() {
    use Value::*;
    assert_eq!(compare_values(&UInt(1), &Int(2)), Ordering::Less);
    assert_eq!(compare_values(&UInt(1), &Float(1.0)), Ordering::Equal);
    assert_eq!(compare_values(&Float(2.5), &Int(2)), Ordering::Greater);
    assert_eq!(compare_values(&Float(f64::NAN), &Float(1.0)), Ordering::Greater);
    assert_eq!(compare_values(&Float(1.0), &Float(f64::NAN)), Ordering::Less);
    assert_eq!(compare_values(&Float(f64::NAN), &Float(f64::NAN)), Ordering::Equal);
    assert_eq!(compare_values(&Str("a".into()), &Str("b".into())), Ordering::Less);
    assert_eq!(compare_values(&Str("z".into()), &UInt(999)), Ordering::Greater);
    assert_eq!(compare_values(&UInt(999), &Str("z".into())), Ordering::Less);

    assert_eq!(Float(f64::NAN), Float(f64::NAN));
    assert_ne!(UInt(1), Int(1));
    assert_eq!(UInt(1).natural_dtype(), DataType::UInt64);
    assert_eq!(Int(1).natural_dtype(), DataType::Int64);
    assert_eq!(Float(1.0).natural_dtype(), DataType::Float64);
    assert_eq!(Str("".into()).natural_dtype(), DataType::String);
    assert_eq!(UInt(7).to_i128(), Some(7));
    assert_eq!(Float(1.0).to_i128(), None);
    assert_eq!(Int(-2).to_f64(), Some(-2.0));
    assert_eq!(Str("2".into()).to_f64(), None);
}

#[test]
fn key_value_normalisation() {
    assert_eq!(KeyValue::from_value(&Value::UInt(7)), KeyValue::from_value(&Value::Int(7)));
    assert_eq!(
        KeyValue::from_value(&Value::Float(-0.0)),
        KeyValue::from_value(&Value::Float(0.0))
    );
    assert_eq!(
        KeyValue::from_value(&Value::Float(f64::NAN)),
        KeyValue::from_value(&Value::Float(f64::NAN))
    );
    let mut set = HashSet::new();
    set.insert(KeyValue::from_value(&Value::UInt(42)));
    assert!(set.contains(&KeyValue::from_value(&Value::Int(42))));
    assert!(!set.contains(&KeyValue::from_value(&Value::Float(42.0))));
    assert!(set.contains(&KeyValue::from_value(&Value::UInt(42)).clone()));
    assert_ne!(
        KeyValue::from_value(&Value::Str("42".into())),
        KeyValue::from_value(&Value::UInt(42))
    );
}

#[test]
fn column_from_values_and_access() {
    let c = Column::from_values(
        DataType::UInt8,
        &[Value::UInt(1), Value::Int(2), Value::Str("3".into())],
    )
    .unwrap();
    assert_eq!(c.dtype(), DataType::UInt8);
    assert_eq!(c.len(), 3);
    assert_eq!(c.get(0), Value::UInt(1));
    assert_eq!(c.get(1), Value::UInt(2));
    assert_eq!(c.get(2), Value::UInt(3));
    assert!(Column::from_values(DataType::UInt8, &[Value::UInt(300)]).is_err());
    assert!(Column::from_values(DataType::Int8, &[Value::Str("x".into())]).is_err());
    assert!(Column::empty(DataType::String).is_empty());

    let r = Column::repeat(&Value::UInt(7), 3);
    assert_eq!(r.len(), 3);
    assert_eq!(r.dtype(), DataType::UInt64);
    assert_eq!(r.get(2), Value::UInt(7));
    assert_eq!(Column::repeat(&Value::Str("a".into()), 2).dtype(), DataType::String);

    let f = Column::Float32(vec![1.5, 2.5]);
    assert_eq!(f.get(1), Value::Float(2.5));
    assert_eq!(f.min_max(), Some((Value::Float(1.5), Value::Float(2.5))));
    assert_eq!(Column::empty(DataType::UInt8).min_max(), None);
    assert_eq!(
        Column::UInt8(vec![3, 1, 2]).key_values(),
        vec![
            KeyValue::from_value(&Value::UInt(3)),
            KeyValue::from_value(&Value::UInt(1)),
            KeyValue::from_value(&Value::UInt(2))
        ]
    );
}

#[test]
fn column_filter_take_slice_concat() {
    let c = Column::UInt32(vec![10, 20, 30, 40, 50]);
    assert_eq!(c.filter(&[true, false, true, false, true]), Column::UInt32(vec![10, 30, 50]));
    assert_eq!(c.take(&[4, 0]), Column::UInt32(vec![50, 10]));
    assert_eq!(c.slice(1, 3), Column::UInt32(vec![20, 30, 40]));
    assert_eq!(c.slice(5, 0), Column::UInt32(vec![]));
    assert_eq!(c.concat(&Column::UInt32(vec![60])).unwrap(), Column::UInt32(vec![10, 20, 30, 40, 50, 60]));
    assert!(c.concat(&Column::UInt64(vec![1])).is_err());

    let s = Column::String(vec!["a".into(), "b".into()]);
    assert_eq!(s.take(&[1, 0, 1]).get(0), Value::Str("b".into()));
    assert_eq!(s.slice(0, 1).len(), 1);
}

#[test]
fn column_slicing_of_filter_and_take_preserve_empty() {
    let c = Column::Int8(vec![-1, 2, -3]);
    assert_eq!(c.filter(&[false, false, false]).len(), 0);
    assert_eq!(c.take(&[]).len(), 0);
    assert_eq!(c.filter(&[true, false, false]).get(0), Value::Int(-1));
}

#[test]
fn column_compare_and_truthy() {
    let a = Column::UInt8(vec![1, 2, 3]);
    let b = Column::UInt64(vec![2, 2, 1]);
    assert_eq!(a.compare(&b, clickhouse_rt::column::CmpOp::Lt).unwrap(), Column::UInt8(vec![1, 0, 0]));
    assert_eq!(a.compare(&b, clickhouse_rt::column::CmpOp::Eq).unwrap(), Column::UInt8(vec![0, 1, 0]));
    assert_eq!(a.compare(&b, clickhouse_rt::column::CmpOp::Ne).unwrap(), Column::UInt8(vec![1, 0, 1]));
    assert_eq!(a.compare(&b, clickhouse_rt::column::CmpOp::Ge).unwrap(), Column::UInt8(vec![0, 1, 1]));

    let fa = Column::Float64(vec![1.5, f64::NAN]);
    let fb = Column::Float64(vec![1.5, 1.0]);
    assert_eq!(fa.compare(&fb, clickhouse_rt::column::CmpOp::Eq).unwrap(), Column::UInt8(vec![1, 0]));
    assert_eq!(fa.compare(&fb, clickhouse_rt::column::CmpOp::Ne).unwrap(), Column::UInt8(vec![0, 1]));
    assert_eq!(fa.compare(&fb, clickhouse_rt::column::CmpOp::Gt).unwrap(), Column::UInt8(vec![0, 0]));

    let s1 = Column::String(vec!["a".into(), "b".into()]);
    let s2 = Column::String(vec!["b".into(), "b".into()]);
    assert_eq!(s1.compare(&s2, clickhouse_rt::column::CmpOp::Lt).unwrap(), Column::UInt8(vec![1, 0]));
    assert!(s1.compare(&a.slice(0, 2), clickhouse_rt::column::CmpOp::Eq).is_err());
    assert!(a.compare(&Column::UInt8(vec![1]), clickhouse_rt::column::CmpOp::Eq).is_err());

    assert!(Column::UInt8(vec![0, 1, 2]).truthy().unwrap().iter().copied().eq([false, true, true]));
    assert!(Column::String(vec!["x".into()]).truthy().is_err());
}

#[test]
fn column_arithmetic_typing_and_values() {
    use clickhouse_rt::column::ArithOp::*;
    let a = Column::UInt8(vec![200, 100]);
    let b = Column::UInt16(vec![100, 300]);
    let sum = a.binary_arith(Add, &b).unwrap();
    assert_eq!(sum.dtype(), DataType::UInt64);
    assert_eq!(sum.get(0), Value::UInt(300));
    assert_eq!(a.binary_arith(Sub, &Column::UInt8(vec![50, 50])).unwrap().get(0), Value::UInt(150));

    let i = Column::Int8(vec![-5, 7]);
    let u = Column::UInt8(vec![2, 3]);
    let prod = i.binary_arith(Mul, &u).unwrap();
    assert_eq!(prod.dtype(), DataType::Int64);
    assert_eq!(prod.get(0), Value::Int(-10));
    assert_eq!(prod.get(1), Value::Int(21));
    assert_eq!(i.binary_arith(Mod, &u).unwrap().get(0), Value::Int(-1));

    let seven = Column::UInt64(vec![7]);
    let two = Column::UInt64(vec![2]);
    let q = seven.binary_arith(Div, &two).unwrap();
    assert_eq!(q.dtype(), DataType::Float64);
    assert_eq!(q.get(0), Value::Float(3.5));
    assert_eq!(seven.binary_arith(Mod, &two).unwrap().get(0), Value::UInt(1));
    assert!(seven.binary_arith(Mod, &Column::UInt64(vec![0])).is_err());
    assert_eq!(
        Column::Float64(vec![7.5]).binary_arith(Mod, &Column::UInt8(vec![2])).unwrap(),
        Column::Float64(vec![1.5])
    );
    let inf = seven.binary_arith(Div, &Column::UInt64(vec![0])).unwrap();
    assert_eq!(inf.get(0), Value::Float(f64::INFINITY));
    assert!(seven.binary_arith(Add, &Column::UInt64(vec![1, 2])).is_err());
    assert!(Column::String(vec!["a".into()]).binary_arith(Add, &u).is_err());

    assert_eq!(Column::UInt8(vec![5]).neg().unwrap(), Column::Int64(vec![-5]));
    assert_eq!(Column::Float64(vec![1.5]).neg().unwrap(), Column::Float64(vec![-1.5]));
    assert_eq!(Column::UInt8(vec![0, 1, 5]).not().unwrap(), Column::UInt8(vec![1, 0, 0]));
    assert!(Column::String(vec!["x".into()]).neg().is_err());
}

#[test]
fn column_choose_and_common_type() {
    let t = Column::Int8(vec![-1, 2]);
    let e = Column::Float64(vec![0.5, 0.5]);
    let chosen = Column::choose(&[true, false], &t, &e).unwrap();
    assert_eq!(chosen.dtype(), DataType::Float64);
    assert_eq!(chosen.get(0), Value::Float(-1.0));
    assert_eq!(chosen.get(1), Value::Float(0.5));

    let same = Column::choose(&[true], &Column::String(vec!["a".into()]), &Column::String(vec!["b".into()])).unwrap();
    assert_eq!(same.get(0), Value::Str("a".into()));
    assert!(Column::choose(&[true], &t, &Column::String(vec!["s".into()])).is_err());

    assert_eq!(common_type(DataType::UInt8, DataType::UInt8).unwrap(), DataType::UInt8);
    assert_eq!(common_type(DataType::UInt8, DataType::Int8).unwrap(), DataType::Int64);
    assert_eq!(common_type(DataType::Int32, DataType::UInt64).unwrap(), DataType::Int64);
    assert_eq!(common_type(DataType::UInt32, DataType::Float32).unwrap(), DataType::Float64);
    assert_eq!(common_type(DataType::String, DataType::String).unwrap(), DataType::String);
    assert!(common_type(DataType::String, DataType::UInt8).is_err());
}

#[test]
fn block_construction_and_operations() {
    let b = Block::from_columns(
        vec!["a".into(), "b".into()],
        vec![Column::UInt8(vec![1, 2, 3]), Column::String(vec!["x".into(), "y".into(), "z".into()])],
    )
    .unwrap();
    assert_eq!(b.num_rows, 3);
    assert_eq!(b.num_columns(), 2);
    assert_eq!(b.column_index("b"), Some(1));
    assert_eq!(b.column("a").unwrap().len(), 3);
    assert_eq!(b.row(1), vec![Value::UInt(2), Value::Str("y".into())]);
    assert_eq!(
        b.schema(),
        vec![ColumnDef::new("a", DataType::UInt8), ColumnDef::new("b", DataType::String)]
    );

    assert!(Block::from_columns(vec!["a".into()], vec![Column::UInt8(vec![1]), Column::UInt8(vec![2])]).is_err());
    let with_rows = Block::with_rows(2, vec![], vec![]).unwrap();
    assert_eq!(with_rows.num_rows, 2);
    assert!(Block::with_rows(2, vec!["a".into()], vec![Column::UInt8(vec![1])]).is_err());

    let filtered = b.filter(&[true, false, true]);
    assert_eq!(filtered.num_rows, 2);
    assert_eq!(filtered.column("a").unwrap().get(1), Value::UInt(3));
    let taken = b.take(&[2, 0]);
    assert_eq!(taken.row(0), vec![Value::UInt(3), Value::Str("z".into())]);
    let sliced = b.slice(1, 2);
    assert_eq!(sliced.row(0), vec![Value::UInt(2), Value::Str("y".into())]);
    let selected = b.select_columns(&[1]);
    assert_eq!(selected.names, vec!["b"]);
    assert_eq!(selected.num_rows, 3);
    let renamed = b.rename_columns(|n| format!("t.{}", n));
    assert_eq!(renamed.names, vec!["t.a", "t.b"]);

    let joined = Block::concat(&[b.clone(), b.slice(0, 1)]).unwrap();
    assert_eq!(joined.num_rows, 4);
    assert_eq!(joined.column("a").unwrap().get(3), Value::UInt(1));
    assert!(Block::concat(&[b.clone(), renamed]).is_err());
    assert_eq!(Block::concat(&[]).unwrap().num_rows, 0);

    let empty = Block::empty_with_schema(&[ColumnDef::new("a", DataType::UInt8)]);
    assert_eq!(empty.num_rows, 0);
    assert_eq!(empty.names, vec!["a"]);
    assert_eq!(empty.columns[0].dtype(), DataType::UInt8);

    let zero = Block::empty_with_rows(5);
    let f = zero.filter(&[true, false, true, false, true]);
    assert_eq!(f.num_rows, 3);
    assert_eq!(f.num_columns(), 0);
    let concat_zero = Block::concat(&[zero.slice(0, 2), zero.slice(2, 3)]).unwrap();
    assert_eq!(concat_zero.num_rows, 5);
}

#[test]
fn find_column_rules() {
    let schema = vec![
        ColumnDef::new("a.id", DataType::UInt32),
        ColumnDef::new("a.name", DataType::String),
        ColumnDef::new("b.id", DataType::UInt32),
        ColumnDef::new("plain", DataType::UInt8),
    ];
    assert_eq!(find_column(&schema, None, "plain").unwrap(), 3);
    assert_eq!(find_column(&schema, None, "name").unwrap(), 1);
    assert_eq!(find_column(&schema, Some("a"), "id").unwrap(), 0);
    assert_eq!(find_column(&schema, Some("b"), "id").unwrap(), 2);
    assert_eq!(find_column(&schema, None, "a.id").unwrap(), 0);
    assert_eq!(find_column(&schema, None, "id").unwrap_err().message(), "Ambiguous identifier 'id'");
    assert_eq!(find_column(&schema, Some("c"), "id").unwrap_err().message(), "Unknown identifier 'c.id'");
    assert_eq!(find_column(&schema, None, "zzz").unwrap_err().message(), "Unknown identifier 'zzz'");
}

fn toks(sql: &str) -> Vec<Token> {
    tokenize(sql).unwrap()
}

#[test]
fn lexer_basics() {
    let t = toks("SELECT a_1, 1.5, . FROM t WHERE x <> 2 AND y <= 3 -- comment\n; /* block */");
    assert_eq!(t[0], Token::Ident("SELECT".into()));
    assert_eq!(t[1], Token::Ident("a_1".into()));
    assert_eq!(t[2], Token::Comma);
    assert_eq!(t[3], Token::Number("1.5".into()));
    assert_eq!(t[4], Token::Comma);
    assert_eq!(t[5], Token::Dot);
    assert_eq!(t[6], Token::Ident("FROM".into()));
    assert_eq!(t[7], Token::Ident("t".into()));
    assert_eq!(t[8], Token::Ident("WHERE".into()));
    assert_eq!(t[9], Token::Ident("x".into()));
    assert_eq!(t[10], Token::Ne);
    assert_eq!(t[11], Token::Number("2".into()));
    assert_eq!(t[12], Token::Ident("AND".into()));
    assert_eq!(t[14], Token::Le);
    assert_eq!(*t.last().unwrap(), Token::Eof);
    assert_eq!(t.len(), 18);

    assert_eq!(toks("a >= b != c = d < e > f + g - h * i / j % k").len(), 22);
    assert_eq!(toks("1e3 2E-2")[0], Token::Number("1e3".into()));
    assert_eq!(toks("1e3 2E-2")[1], Token::Number("2E-2".into()));

    let t = toks("'it''s' 'a\\nb' \"quoted id\" `back tick`");
    assert_eq!(t[0], Token::Str("it's".into()));
    assert_eq!(t[1], Token::Str("a\nb".into()));
    assert_eq!(t[2], Token::Ident("quoted id".into()));
    assert_eq!(t[3], Token::Ident("back tick".into()));

    assert!(tokenize("\"unterminated").is_err());
    assert!(tokenize("SELECT !").is_err());
    assert_eq!(tokenize("").unwrap(), vec![Token::Eof]);
    assert_eq!(tokenize("  -- only a comment").unwrap(), vec![Token::Eof]);
}

#[test]
fn parser_create_table_ast() {
    let stmt = parse_statement(
        "CREATE TABLE IF NOT EXISTS default.t (\
            a UInt32, b Float64, c String) \
         ENGINE = MergeTree() ORDER BY (a, c) SETTINGS index_granularity = 4, max_parts_before_merge = 8",
    )
    .unwrap();
    match stmt {
        Statement::CreateTable(c) => {
            assert!(c.if_not_exists);
            assert_eq!(c.name, "default.t");
            assert_eq!(c.columns.len(), 3);
            assert_eq!(c.columns[0].name, "a");
            assert_eq!(c.columns[0].dtype, DataType::UInt32);
            assert_eq!(c.columns[1].dtype, DataType::Float64);
            assert_eq!(c.columns[2].dtype, DataType::String);
            assert_eq!(c.engine.kind, EngineKindAst::MergeTree);
            assert_eq!(c.engine.order_by, Some(vec!["a".to_string(), "c".to_string()]));
            assert_eq!(
                c.engine.settings,
                vec![("index_granularity".to_string(), 4), ("max_parts_before_merge".to_string(), 8)]
            );
        }
        other => panic!("unexpected {:?}", other),
    }

    let stmt = parse_statement("CREATE TABLE t (a UInt8) ENGINE = MergeTree ORDER BY tuple()").unwrap();
    match stmt {
        Statement::CreateTable(c) => {
            assert!(!c.if_not_exists);
            assert_eq!(c.engine.kind, EngineKindAst::MergeTree);
            assert_eq!(c.engine.order_by, Some(vec![]));
        }
        other => panic!("unexpected {:?}", other),
    }

    let stmt = parse_statement("CREATE TABLE t (a UInt8) ENGINE = MergeTree ORDER BY a").unwrap();
    if let Statement::CreateTable(c) = stmt {
        assert_eq!(c.engine.order_by, Some(vec!["a".to_string()]));
    }

    let stmt = parse_statement("CREATE TABLE t (a UInt8) ENGINE = Memory").unwrap();
    if let Statement::CreateTable(c) = stmt {
        assert_eq!(c.engine.kind, EngineKindAst::Memory);
        assert_eq!(c.engine.order_by, None);
    }
}

#[test]
fn parser_select_and_dml_ast() {
    let stmt = parse_statement(
        "SELECT DISTINCT a, sum(b) AS total FROM t AS x INNER JOIN u ON x.id = u.id \
         WHERE a > 1 GROUP BY a HAVING sum(b) > 2 ORDER BY total DESC, a ASC LIMIT 3 OFFSET 1",
    )
    .unwrap();
    match stmt {
        Statement::Select(s) => {
            assert!(s.distinct);
            assert_eq!(s.items.len(), 2);
            assert_eq!(s.items[0].expr, Expr::Ident { qualifier: None, name: "a".into() });
            assert_eq!(s.items[1].alias.as_deref(), Some("total"));
            assert_eq!(s.from.as_ref().unwrap().alias.as_deref(), Some("x"));
            let join = s.join.as_ref().unwrap();
            assert_eq!(join.table.name, "u");
            assert!(s.where_clause.is_some());
            assert_eq!(s.group_by.len(), 1);
            assert!(s.having.is_some());
            assert_eq!(s.order_by.len(), 2);
            assert!(s.order_by[0].desc);
            assert!(!s.order_by[1].desc);
            assert_eq!(s.limit, Some(3));
            assert_eq!(s.offset, 1);
        }
        other => panic!("unexpected {:?}", other),
    }

    // LIMIT offset, count form, and default offset
    if let Statement::Select(s) = parse_statement("SELECT a FROM t LIMIT 5, 10").unwrap() {
        assert_eq!(s.offset, 5);
        assert_eq!(s.limit, Some(10));
    } else {
        panic!("expected select");
    }
    if let Statement::Select(s) = parse_statement("SELECT a FROM t LIMIT 7").unwrap() {
        assert_eq!(s.offset, 0);
        assert_eq!(s.limit, Some(7));
    }

    // Expression precedence: AND before OR, comparison before NOT, * before +
    if let Statement::Select(s) = parse_statement("SELECT 1 + 2 * 3 = 7 AND 1 OR 0").unwrap() {
        match &s.items[0].expr {
            Expr::Binary { op: BinaryOp::Or, left, .. } => match left.as_ref() {
                Expr::Binary { op: BinaryOp::And, left, .. } => match left.as_ref() {
                    Expr::Binary { op: BinaryOp::Eq, left, right } => {
                        assert_eq!(right.as_ref(), &Expr::Literal(Value::UInt(7)));
                        assert!(matches!(left.as_ref(), Expr::Binary { op: BinaryOp::Add, .. }));
                    }
                    other => panic!("unexpected {:?}", other),
                },
                other => panic!("unexpected {:?}", other),
            },
            other => panic!("unexpected {:?}", other),
        }
    }

    // INSERT variants
    match parse_statement("INSERT INTO db.t (a, b) VALUES (1, 'x'), (2 + 3, -4.5)").unwrap() {
        Statement::Insert(i) => {
            assert_eq!(i.table, "db.t");
            assert_eq!(i.columns, Some(vec!["a".to_string(), "b".to_string()]));
            match i.source {
                InsertSource::Values(rows) => {
                    assert_eq!(rows.len(), 2);
                    assert_eq!(rows[0].len(), 2);
                    assert_eq!(rows[1][0].display_name(), "2 + 3");
                }
                _ => panic!("expected VALUES"),
            }
        }
        other => panic!("unexpected {:?}", other),
    }
    match parse_statement("INSERT INTO t SELECT a FROM u WHERE b = 1").unwrap() {
        Statement::Insert(i) => {
            assert!(i.columns.is_none());
            assert!(matches!(i.source, InsertSource::Select(_)));
        }
        other => panic!("unexpected {:?}", other),
    }

    // Other statements
    assert!(matches!(parse_statement("DROP TABLE IF EXISTS t").unwrap(), Statement::DropTable { if_exists: true, .. }));
    assert!(matches!(parse_statement("SHOW TABLES").unwrap(), Statement::ShowTables));
    assert!(matches!(parse_statement("DESCRIBE TABLE t").unwrap(), Statement::DescribeTable { .. }));
    assert!(matches!(parse_statement("DESC t").unwrap(), Statement::DescribeTable { .. }));
    assert!(matches!(parse_statement("EXPLAIN SELECT 1").unwrap(), Statement::Explain(_)));
    assert!(matches!(parse_statement("OPTIMIZE TABLE t FINAL").unwrap(), Statement::Optimize { final_flag: true, .. }));
    assert!(matches!(parse_statement("OPTIMIZE TABLE t").unwrap(), Statement::Optimize { final_flag: false, .. }));
    // Trailing semicolons are tolerated for single statements.
    assert!(matches!(parse_statement("SHOW TABLES;;;").unwrap(), Statement::ShowTables));
    // Function call with DISTINCT and CAST AST.
    if let Statement::Select(s) = parse_statement("SELECT count(DISTINCT a), CAST(b AS UInt64) FROM t").unwrap() {
        match &s.items[0].expr {
            Expr::Call { name, distinct, .. } => {
                assert_eq!(name, "count");
                assert!(*distinct);
            }
            other => panic!("unexpected {:?}", other),
        }
        assert!(matches!(s.items[1].expr, Expr::Cast { dtype: DataType::UInt64, .. }));
    }
}

#[test]
fn parser_error_messages() {
    let cases = [
        ("SELECT 1 +", "Expected expression"),
        ("INSERT INTO", "Expected table name"),
        ("INSERT INTO t VALUES", "Expected '('"),
        ("INSERT INTO t VALUES ()", "Empty VALUES tuple"),
        ("SELECT a FROM t WHERE", "Expected expression"),
        ("SELECT a FROM t ORDER BY", "Expected expression"),
        ("SELECT a FROM t LIMIT", "Expected a non-negative integer"),
        ("SELECT a FROM t GROUP a", "Expected BY"),
        ("SELECT a FROM t HAVING", "Expected expression"),
        ("CREATE TABLE t (a) ENGINE = Memory", "Expected data type name"),
        ("CREATE TABLE t (a UInt8) ENGINE Memory", "Expected '=' after ENGINE"),
        ("CREATE TABLE t (a UInt8) ENGINE = MergeTree ORDER BY (a", "Expected ')'"),
        ("CREATE TABLE t (a UInt8) ENGINE = MergeTree ORDER BY tuple(", "Expected ')'"),
        ("CREATE TABLE t () ENGINE = Memory", "at least one column"),
        ("SELECT a FROM t JOIN u", "Expected ON"),
        ("EXPLAIN AST SELECT 1", "EXPLAIN AST is not supported"),
        ("OPTIMIZE TABLE t DEDUPLICATE", "Unsupported clause"),
        ("SELECT a.b.c FROM t", "Three-part column references are not supported"),
        ("UPDATE t SET a = 1", "Unsupported or invalid statement"),
    ];
    for (sql, needle) in cases {
        let err = parse_statement(sql).expect_err(sql);
        assert!(
            err.message().contains(needle),
            "`{}` gave `{}`, expected it to contain `{}`",
            sql,
            err.message(),
            needle
        );
    }
}
