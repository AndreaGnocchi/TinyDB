use std::{collections::HashSet, error::Error, fmt};

use crate::{sql::ast::{BinaryOp, Expr, UnaryOp}, tables::value::{DataType, Value}};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EvalError {
  DuplicateTable {
    table: String,
  },
  UnknownTable {
    table: String,
  },
  UnknownColumn {
    table: Option<String>,
    column: String,
  },
  AmbiguousColumn {
    table: Option<String>,
    column: String,
  },
  ColumnIndexOutOfBounds {
    index: usize,
  },
  TypeMismatch {
    expected: &'static str,
    got: Option<DataType>,
  },
  ComparisonTypeMismatch {
    left: DataType,
    right: DataType,
  },
  DivisionByZero,
  IntegerOverflow,
  FloatOverflow,
}

pub type Result<T> = std::result::Result<T, EvalError>;

impl fmt::Display for EvalError {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    match self {
      EvalError::DuplicateTable { table } => {
        write!(f, "table '{table}' specified more than once")
      }
      EvalError::UnknownTable { table } => write!(f, "unknown table '{table}'"),
      EvalError::UnknownColumn {
        table: Some(t),
        column,
      } => write!(f, "unknown column '{t}.{column}'"),
      EvalError::UnknownColumn {
        table: None,
        column,
      } => write!(f, "unknown column '{column}'"),
      EvalError::AmbiguousColumn {
        table: Some(t),
        column,
      } => write!(f, "ambiguous column reference '{t}.{column}'"),
      EvalError::AmbiguousColumn {
        table: None,
        column,
      } => write!(f, "ambiguous column reference '{column}'"),
      EvalError::ColumnIndexOutOfBounds { index } => {
        write!(f, "bound column index {index} out of bounds for row")
      }
      EvalError::TypeMismatch { expected, got } => match got {
        Some(ty) => write!(f, "type mismatch: expected {expected}, got {ty}"),
        None => write!(f, "type mismatch: expected {expected}, got NULL"),
      },
      EvalError::ComparisonTypeMismatch { left, right } => {
        write!(f, "cannot compare {left} and {right}")
      }
      EvalError::DivisionByZero => write!(f, "division by zero"),
      EvalError::IntegerOverflow => write!(f, "integer overflow"),
      EvalError::FloatOverflow => write!(f, "floating point overflow"),
    }
  }
}

impl Error for EvalError {}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScopeTable {
  pub name: String,
  pub columns: Vec<String>,
}

impl ScopeTable {
  pub fn new(name: impl Into<String>, columns: Vec<String>) -> Self {
    Self {
      name: name.into(),
      columns,
    }
  }
}

#[derive(Debug, Clone, Default)]
pub struct Scope {
  tables: Vec<ScopeTable>,
  offsets: Vec<usize>,
  total_columns: usize,
}

impl Scope {
  pub fn new(tables: Vec<ScopeTable>) -> Result<Self> {
    let mut seen = HashSet::with_capacity(tables.len());
    let mut offsets = Vec::with_capacity(tables.len());
    let mut total = 0;

    for t in &tables {
      let key = t.name.to_ascii_lowercase();
      if !seen.insert(key) {
        return Err(EvalError::DuplicateTable {
          table: t.name.clone(),
        });
      }
      offsets.push(total);
      total += t.columns.len();
    }

    Ok(Self {
      tables,
      offsets,
      total_columns: total,
    })
  }

  pub fn single(name: impl Into<String>, columns: Vec<String>) -> Result<Self> {
    Self::new(vec![ScopeTable::new(name, columns)])
  }

  pub fn len(&self) -> usize {
    self.total_columns
  }

  pub fn is_empty(&self) -> bool {
    self.total_columns == 0
  }

  pub fn resolve(&self, table: Option<&str>, column: &str) -> Result<usize> {
    match table {
      Some(tbl_name) => {
        let mut matched_table: Option<(usize, usize)> = None;
        let mut found_any_table = false;
        
        for (t_idx, t) in self.tables.iter().enumerate() {
          if t.name.eq_ignore_ascii_case(tbl_name) {
            found_any_table = true;
            if let Some(c_idx) = t.columns.iter().position(|c| c.eq_ignore_ascii_case(column)) {
              if matched_table.is_some() {
                return Err(EvalError::AmbiguousColumn {
                  table: Some(tbl_name.to_owned()),
                  column: column.to_owned(),
                });
              }
              matched_table = Some((t_idx, c_idx));
            }
          }
        }

        if !found_any_table {
          return Err(EvalError::UnknownTable {
            table: tbl_name.to_owned(),
          });
        }
        
        let (t_idx, c_idx) = matched_table.ok_or_else(|| EvalError::UnknownColumn {
          table: Some(tbl_name.to_owned()),
          column: column.to_owned(),
        })?;
        
        Ok(self.offsets[t_idx] + c_idx)
      }
      None => {
        let mut resolved: Option<usize> = None;

        for (t_idx, t) in self.tables.iter().enumerate() {
          if let Some(c_idx) = t.columns.iter().position(|c| c.eq_ignore_ascii_case(column)) {
            if resolved.is_some() {
              return Err(EvalError::AmbiguousColumn {
                table: None,
                column: column.to_owned(),
              });
            }
            resolved = Some(self.offsets[t_idx] + c_idx);
          }
        }

        resolved.ok_or_else(|| EvalError::UnknownColumn {
          table: None,
          column: column.to_owned(),
        })
      }
    }
  }
}

#[derive(Debug, Clone, PartialEq)]
pub enum BoundExpr {
  Literal(Value),
  Column(usize),
  Unary {
    op: UnaryOp,
    expr: Box<BoundExpr>,
  },
  Binary {
    left: Box<BoundExpr>,
    op: BinaryOp,
    right: Box<BoundExpr>,
  },
  IsNull {
    expr: Box<BoundExpr>,
    negated: bool,
  },
}

pub fn bind_expr(expr: &Expr, scope: &Scope) -> Result<BoundExpr> {
  match expr {
    Expr::Literal(v) => {
      if let Value::Float(f) = v {
        if !f.is_finite() {
          return Err(EvalError::FloatOverflow);
        }
      }
      Ok(BoundExpr::Literal(v.clone()))
    }
    Expr::ColumnRef { table, column } => {
      let idx = scope.resolve(table.as_deref(), column)?;

      Ok(BoundExpr::Column(idx))
    }
    Expr::Unary { op, expr } => Ok(BoundExpr::Unary {
      op: *op,
      expr: Box::new(bind_expr(expr, scope)?),
    }),
    Expr::Binary { left, op, right } => Ok(BoundExpr::Binary {
      left: Box::new(bind_expr(left, scope)?),
      op: *op,
      right: Box::new(bind_expr(right, scope)?),
    }),
    Expr::IsNull { expr, negated } => Ok(BoundExpr::IsNull {
      expr: Box::new(bind_expr(expr, scope)?),
      negated: *negated,
    }),
  }
}

pub fn eval_bound(expr: &BoundExpr, row: &[Value]) -> Result<Value> {
  match expr {
    BoundExpr::Literal(v) => Ok(v.clone()),
    BoundExpr::Column(idx) => row
      .get(*idx)
      .cloned()
      .ok_or(EvalError::ColumnIndexOutOfBounds { index: *idx }),
    BoundExpr::IsNull { expr, negated } => {
      let val = eval_bound(expr, row)?;
      let is_null = matches!(val, Value::Null);
      Ok(Value::Bool(if *negated { !is_null } else { is_null }))
    }
    BoundExpr::Unary { op, expr } => {
      let val = eval_bound(expr, row)?;
      eval_unary(*op, val)
    }
    BoundExpr::Binary { left, op, right } => {
      let l = eval_bound(left, row)?;
      match (op, &l) {
        (BinaryOp::And, Value::Bool(false)) => return Ok(Value::Bool(false)),
        (BinaryOp::Or, Value::Bool(true)) => return Ok(Value::Bool(true)),
        _ => {}
      }
      let r = eval_bound(right, row)?;
      eval_binary(l, *op, r)
    }
  }
}

pub fn eval_const(expr: &Expr) -> Result<Value> {
  let scope = Scope::new(Vec::new())?;
  let bound = bind_expr(expr, &scope)?;
  eval_bound(&bound, &[])
}

pub fn eval_expr(expr: &Expr, scope: &Scope, row: &[Value]) -> Result<Value> {
  let bound = bind_expr(expr, scope)?;
  eval_bound(&bound, row)
}

pub fn eval_predicate(expr: &BoundExpr, row: &[Value]) -> Result<bool> {
  match eval_bound(expr, row)? {
    Value::Bool(b) => Ok(b),
    Value::Null => Ok(false),
    other => Err(EvalError::TypeMismatch {
      expected: "BOOLEAN",
      got: other.data_type(),
    }),
  }
}

pub fn coerce(value: Value, target: DataType) -> Result<Value> {
  match (&value, target) {
    (Value::Null, _) => Ok(Value::Null),
    (Value::Int(_), DataType::Int) => Ok(value),
    (Value::Int(n), DataType::Float) => Ok(Value::Float(*n as f64)),
    (Value::Float(_), DataType::Float) => Ok(value),
    (Value::Text(_), DataType::Text) => Ok(value),
    (Value::Bool(_), DataType::Bool) => Ok(value),
    (other, _) => Err(EvalError::TypeMismatch {
      expected: match target {
        DataType::Int => "INTEGER",
        DataType::Text => "TEXT",
        DataType::Float => "FLOAT",
        DataType::Bool => "BOOLEAN",
      },
      got: other.data_type(),
    }),
  }
}

fn eval_unary(op: UnaryOp, val: Value) -> Result<Value> {
  match op {
    UnaryOp::Neg => match val {
      Value::Null => Ok(Value::Null),
      Value::Int(n) => n
        .checked_neg()
        .map(Value::Int)
        .ok_or(EvalError::IntegerOverflow),
      Value::Float(f) => {
        let out = -f;
        if !out.is_finite() {
          return Err(EvalError::FloatOverflow);
        }
        Ok(Value::Float(out))
      }
      other => Err(EvalError::TypeMismatch {
        expected: "INTEGER or FLOAT",
        got: other.data_type(),
      }),
    },
    UnaryOp::Not => match val {
      Value::Null => Ok(Value::Null),
      Value::Bool(b) => Ok(Value::Bool(!b)),
      other => Err(EvalError::TypeMismatch {
        expected: "BOOLEAN",
        got: other.data_type(),
      }),
    },
  }
}

fn eval_binary(left: Value, op: BinaryOp, right: Value) -> Result<Value> {
  match op {
    BinaryOp::And => eval_and(left, right),
    BinaryOp::Or => eval_or(left, right),

    BinaryOp::Add | BinaryOp::Sub | BinaryOp::Mul | BinaryOp::Div | BinaryOp::Mod => {
      eval_arith(left, op, right)
    }

    BinaryOp::Eq
      | BinaryOp::NotEq
      | BinaryOp::Lt
      | BinaryOp::LtEq
      | BinaryOp::Gt
      | BinaryOp::GtEq => eval_cmp(left, op, right),
  }
}

fn expect_bool_or_null(val: Value) -> Result<Option<bool>> {
  match val {
    Value::Null => Ok(None),
    Value::Bool(b) => Ok(Some(b)),
    other => Err(EvalError::TypeMismatch {
      expected: "BOOLEAN",
      got: other.data_type(),
    }),
  }
}

fn eval_and(left: Value, right: Value) -> Result<Value> {
  let l = expect_bool_or_null(left)?;
  let r = expect_bool_or_null(right)?;
  match (l, r) {
    (Some(false), _) | (_, Some(false)) => Ok(Value::Bool(false)),
    (Some(true), Some(true)) => Ok(Value::Bool(true)),
    _ => Ok(Value::Null),
  }
}

fn eval_or(left: Value, right: Value) -> Result<Value> {
  let l = expect_bool_or_null(left)?;
  let r = expect_bool_or_null(right)?;
  match (l, r) {
    (Some(true), _) | (_, Some(true)) => Ok(Value::Bool(true)),
    (Some(false), Some(false)) => Ok(Value::Bool(false)),
    _ => Ok(Value::Null),
  }
}

fn eval_arith(left: Value, op: BinaryOp, right: Value) -> Result<Value> {
  match (left, right) {
    (Value::Null, _) | (_, Value::Null) => Ok(Value::Null),

    (Value::Int(a), Value::Int(b)) => match op {
      BinaryOp::Add => a.checked_add(b).map(Value::Int).ok_or(EvalError::IntegerOverflow),
      BinaryOp::Sub => a.checked_sub(b).map(Value::Int).ok_or(EvalError::IntegerOverflow),
      BinaryOp::Mul => a.checked_mul(b).map(Value::Int).ok_or(EvalError::IntegerOverflow),
      BinaryOp::Div => {
        if b == 0 {
          return Err(EvalError::DivisionByZero);
        }
        a.checked_div(b).map(Value::Int).ok_or(EvalError::IntegerOverflow)
      }
      BinaryOp::Mod => {
        if b == 0 {
          return Err(EvalError::DivisionByZero);
        }
        a.checked_rem(b).map(Value::Int).ok_or(EvalError::IntegerOverflow)
      }
      _ => unreachable!(),
    },

    (Value::Int(a), Value::Float(b)) => eval_float_arith(a as f64, op, b),
    (Value::Float(a), Value::Int(b)) => eval_float_arith(a, op, b as f64),
    (Value::Float(a), Value::Float(b)) => eval_float_arith(a, op, b),

    (l, r) => {
      let bad = if matches!(l, Value::Int(_) | Value::Float(_)) {
        r
      } else {
        l
      };
      Err(EvalError::TypeMismatch {
        expected: "numeric",
        got: bad.data_type(),
      })
    }
  }
}

fn eval_float_arith(a: f64, op: BinaryOp, b: f64) -> Result<Value> {
  let out = match op {
    BinaryOp::Add => a + b,
    BinaryOp::Sub => a - b,
    BinaryOp::Mul => a * b,
    BinaryOp::Div => {
      if b == 0.0 {
        return Err(EvalError::DivisionByZero);
      }
      a / b
    }
    BinaryOp::Mod => {
      if b == 0.0 {
        return Err(EvalError::DivisionByZero);
      }
      a % b
    }
    _ => unreachable!(),
  };
  if !out.is_finite() {
    return Err(EvalError::FloatOverflow);
  }
  Ok(Value::Float(out))
}

fn eval_cmp(left: Value, op: BinaryOp, right: Value) -> Result<Value> {
  match (left, right) {
    (Value::Null, _) | (_, Value::Null) => Ok(Value::Null),

    (Value::Int(a), Value::Int(b)) => Ok(Value::Bool(cmp_ord(a.cmp(&b), op))),
    (Value::Float(a), Value::Float(b)) => Ok(Value::Bool(cmp_float(a, b, op))),
    (Value::Int(a), Value::Float(b)) => Ok(Value::Bool(cmp_float(a as f64, b, op))),
    (Value::Float(a), Value::Int(b)) => Ok(Value::Bool(cmp_float(a, b as f64, op))),
    (Value::Text(a), Value::Text(b)) => Ok(Value::Bool(cmp_ord(a.cmp(&b), op))),
    (Value::Bool(a), Value::Bool(b)) => Ok(Value::Bool(cmp_ord(a.cmp(&b), op))),

    (l, r) => Err(EvalError::ComparisonTypeMismatch {
      left: l.data_type().expect("NULL handled above"),
      right: r.data_type().expect("NULL handled above"),
    }),
  }
}

fn cmp_ord(ord: std::cmp::Ordering, op: BinaryOp) -> bool {
  match op {
    BinaryOp::Eq => ord.is_eq(),
    BinaryOp::NotEq => !ord.is_eq(),
    BinaryOp::Lt => ord.is_lt(),
    BinaryOp::LtEq => ord.is_le(),
    BinaryOp::Gt => ord.is_gt(),
    BinaryOp::GtEq => ord.is_ge(),
    _ => unreachable!(),
  }
}

fn cmp_float(a: f64, b: f64, op: BinaryOp) -> bool {
  match op {
    BinaryOp::Eq => a == b,
    BinaryOp::NotEq => a != b,
    BinaryOp::Lt => a < b,
    BinaryOp::LtEq => a <= b,
    BinaryOp::Gt => a > b,
    BinaryOp::GtEq => a >= b,
    _ => unreachable!(),
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  
  fn lit(v: Value) -> Expr {
    Expr::Literal(v)
  }
  fn int(n: i64) -> Expr {
    lit(Value::Int(n))
  }
  fn flt(f: f64) -> Expr {
    lit(Value::Float(f))
  }
  fn txt(s: &str) -> Expr {
    lit(Value::Text(s.to_string()))
  }
  fn boo(b: bool) -> Expr {
    lit(Value::Bool(b))
  }
  fn null() -> Expr {
    lit(Value::Null)
  }
  fn bin(l: Expr, op: BinaryOp, r: Expr) -> Expr {
    Expr::Binary { left: Box::new(l), op, right: Box::new(r) }
  }
  fn un(op: UnaryOp, e: Expr) -> Expr {
    Expr::Unary { op, expr: Box::new(e) }
  }
  fn is_null(e: Expr, negated: bool) -> Expr {
    Expr::IsNull { expr: Box::new(e), negated }
  }
  fn colref(table: Option<&str>, column: &str) -> Expr {
    Expr::ColumnRef { table: table.map(str::to_string), column: column.to_string() }
  }
  fn ev(e: Expr) -> Result<Value> {
    eval_const(&e)
  }
  fn tv(o: Option<bool>) -> Value {
    match o {
      Some(b) => Value::Bool(b),
      None => Value::Null,
    }
  }
  fn cols(names: &[&str]) -> Vec<String> {
    names.iter().map(|s| s.to_string()).collect()
  }
  fn st(name: &str, columns: &[&str]) -> ScopeTable {
    ScopeTable::new(name, cols(columns))
  }
  
  const ARITH_OPS: [BinaryOp; 5] =
    [BinaryOp::Add, BinaryOp::Sub, BinaryOp::Mul, BinaryOp::Div, BinaryOp::Mod];
  const CMP_OPS: [BinaryOp; 6] = [
    BinaryOp::Eq,
    BinaryOp::NotEq,
    BinaryOp::Lt,
    BinaryOp::LtEq,
    BinaryOp::Gt,
    BinaryOp::GtEq,
  ];
  
  #[test]
  fn error_display_messages() {
    let cases: Vec<(EvalError, &str)> = vec![
      (EvalError::DuplicateTable { table: "t".into() }, "table 't' specified more than once"),
      (EvalError::UnknownTable { table: "t".into() }, "unknown table 't'"),
      (EvalError::UnknownColumn { table: Some("t".into()), column: "c".into() }, "unknown column 't.c'"),
      (EvalError::UnknownColumn { table: None, column: "c".into() }, "unknown column 'c'"),
      (EvalError::AmbiguousColumn { table: Some("t".into()), column: "c".into() }, "ambiguous column reference 't.c'"),
      (EvalError::AmbiguousColumn { table: None, column: "c".into() }, "ambiguous column reference 'c'"),
      (EvalError::ColumnIndexOutOfBounds { index: 3 }, "bound column index 3 out of bounds for row"),
      (EvalError::TypeMismatch { expected: "BOOLEAN", got: Some(DataType::Int) }, "type mismatch: expected BOOLEAN, got INTEGER"),
      (EvalError::TypeMismatch { expected: "BOOLEAN", got: None }, "type mismatch: expected BOOLEAN, got NULL"),
      (EvalError::ComparisonTypeMismatch { left: DataType::Int, right: DataType::Text }, "cannot compare INTEGER and TEXT"),
      (EvalError::DivisionByZero, "division by zero"),
      (EvalError::IntegerOverflow, "integer overflow"),
      (EvalError::FloatOverflow, "floating point overflow"),
    ];
    for (err, msg) in cases {
      assert_eq!(err.to_string(), msg);
    }
  }
  
  #[test]
  fn eval_error_is_a_std_error() {
    let e: Box<dyn Error> = Box::new(EvalError::DivisionByZero);
    assert_eq!(e.to_string(), "division by zero");
  }
  
  #[test]
  fn scope_default_and_empty() {
    let s = Scope::default();
    assert_eq!(s.len(), 0);
    assert!(s.is_empty());
    
    let s = Scope::new(vec![]).unwrap();
    assert!(s.is_empty());
  }
  
  #[test]
  fn scope_len_sums_columns_across_tables() {
    let s = Scope::new(vec![st("a", &["x", "y"]), st("b", &["z"])]).unwrap();
    assert_eq!(s.len(), 3);
    assert!(!s.is_empty());
  }
  
  #[test]
  fn scope_with_only_zero_column_tables_is_empty() {
    let s = Scope::new(vec![st("a", &[]), st("b", &[])]).unwrap();
    assert!(s.is_empty());
    assert_eq!(s.len(), 0);
  }
  
  #[test]
  fn scope_single_helper() {
    let s = Scope::single("t", cols(&["a", "b"])).unwrap();
    assert_eq!(s.len(), 2);
    assert_eq!(s.resolve(None, "b").unwrap(), 1);
  }
  
  #[test]
  fn scope_rejects_duplicate_tables_case_insensitively() {
    assert_eq!(
      Scope::new(vec![st("users", &["id"]), st("users", &["id"])]).unwrap_err(),
      EvalError::DuplicateTable { table: "users".into() }
    );
    assert_eq!(
      Scope::new(vec![st("Users", &["id"]), st("USERS", &["id"])]).unwrap_err(),
      EvalError::DuplicateTable { table: "USERS".into() }
    );
  }
  
  #[test]
  fn scope_table_new_accepts_str_and_string() {
    assert_eq!(ScopeTable::new("a", vec![]).name, "a");
    assert_eq!(ScopeTable::new(String::from("b"), vec![]).name, "b");
  }
  
  #[test]
  fn resolve_unqualified_and_qualified() {
    let s = Scope::single("t", cols(&["a", "b", "c"])).unwrap();
    assert_eq!(s.resolve(None, "a").unwrap(), 0);
    assert_eq!(s.resolve(None, "c").unwrap(), 2);
    assert_eq!(s.resolve(Some("t"), "b").unwrap(), 1);
  }
  
  #[test]
  fn resolve_is_case_insensitive() {
    let s = Scope::single("Users", cols(&["Id", "Name"])).unwrap();
    assert_eq!(s.resolve(None, "ID").unwrap(), 0);
    assert_eq!(s.resolve(None, "name").unwrap(), 1);
    assert_eq!(s.resolve(Some("USERS"), "nAmE").unwrap(), 1);
    assert_eq!(s.resolve(Some("users"), "id").unwrap(), 0);
  }
  
  #[test]
  fn resolve_offsets_across_three_tables() {
    let s = Scope::new(vec![
      st("t1", &["a", "b"]),
      st("t2", &["c"]),
      st("t3", &["d", "e", "f"]),
    ])
      .unwrap();
    assert_eq!(s.len(), 6);
    
    assert_eq!(s.resolve(Some("t1"), "a").unwrap(), 0);
    assert_eq!(s.resolve(Some("t1"), "b").unwrap(), 1);
    assert_eq!(s.resolve(Some("t2"), "c").unwrap(), 2);
    assert_eq!(s.resolve(Some("t3"), "d").unwrap(), 3);
    assert_eq!(s.resolve(Some("t3"), "e").unwrap(), 4);
    assert_eq!(s.resolve(Some("t3"), "f").unwrap(), 5);
    
    assert_eq!(s.resolve(None, "c").unwrap(), 2);
    assert_eq!(s.resolve(None, "f").unwrap(), 5);
  }
  
  #[test]
  fn resolve_offsets_skip_zero_column_tables() {
    let s = Scope::new(vec![st("empty", &[]), st("t", &["x"])]).unwrap();
    assert_eq!(s.resolve(Some("t"), "x").unwrap(), 0);
  }
  
  #[test]
  fn resolve_same_column_name_qualified_is_unambiguous() {
    let s = Scope::new(vec![st("a", &["id"]), st("b", &["id"])]).unwrap();
    assert_eq!(s.resolve(Some("a"), "id").unwrap(), 0);
    assert_eq!(s.resolve(Some("b"), "id").unwrap(), 1);
  }
  
  #[test]
  fn resolve_ambiguous_unqualified_column() {
    let s = Scope::new(vec![st("a", &["id"]), st("b", &["ID"])]).unwrap();
    assert_eq!(
      s.resolve(None, "id").unwrap_err(),
      EvalError::AmbiguousColumn { table: None, column: "id".into() }
    );
  }
  
  #[test]
  fn resolve_unknown_column() {
    let s = Scope::single("t", cols(&["a"])).unwrap();
    assert_eq!(
      s.resolve(None, "zzz").unwrap_err(),
      EvalError::UnknownColumn { table: None, column: "zzz".into() }
    );
    assert_eq!(
      s.resolve(Some("t"), "zzz").unwrap_err(),
      EvalError::UnknownColumn { table: Some("t".into()), column: "zzz".into() }
    );
  }
  
  #[test]
  fn resolve_unknown_table() {
    let s = Scope::single("t", cols(&["a"])).unwrap();
    assert_eq!(
      s.resolve(Some("nope"), "a").unwrap_err(),
      EvalError::UnknownTable { table: "nope".into() }
    );
  }
  
  #[test]
  fn resolve_column_that_exists_only_in_another_table_is_unknown_for_qualified() {
    let s = Scope::new(vec![st("a", &["x"]), st("b", &["y"])]).unwrap();
    assert_eq!(
      s.resolve(Some("a"), "y").unwrap_err(),
      EvalError::UnknownColumn { table: Some("a".into()), column: "y".into() }
    );
  }
  
  #[test]
  fn resolve_on_empty_scope() {
    let s = Scope::default();
    assert_eq!(
      s.resolve(None, "a").unwrap_err(),
      EvalError::UnknownColumn { table: None, column: "a".into() }
    );
    assert_eq!(
      s.resolve(Some("t"), "a").unwrap_err(),
      EvalError::UnknownTable { table: "t".into() }
    );
  }
  
  #[test]
  fn resolve_duplicate_column_names_within_one_table_picks_first() {
    let s = Scope::single("t", cols(&["a", "A"])).unwrap();
    assert_eq!(s.resolve(None, "a").unwrap(), 0);
    assert_eq!(s.resolve(Some("t"), "a").unwrap(), 0);
  }
  
  #[test]
  fn bind_literal_and_column() {
    let s = Scope::single("t", cols(&["a", "b"])).unwrap();
    assert_eq!(bind_expr(&int(5), &s).unwrap(), BoundExpr::Literal(Value::Int(5)));
    assert_eq!(bind_expr(&colref(None, "b"), &s).unwrap(), BoundExpr::Column(1));
    assert_eq!(bind_expr(&colref(Some("t"), "a"), &s).unwrap(), BoundExpr::Column(0));
  }
  
  #[test]
  fn bind_preserves_structure() {
    let s = Scope::single("t", cols(&["a"])).unwrap();
    let e = bin(
      un(UnaryOp::Neg, colref(None, "a")),
      BinaryOp::Add,
      is_null(int(1), true).clone(),
    );
    let bound = bind_expr(&e, &s).unwrap();
    assert_eq!(
      bound,
      BoundExpr::Binary {
        left: Box::new(BoundExpr::Unary {
          op: UnaryOp::Neg,
          expr: Box::new(BoundExpr::Column(0)),
        }),
        op: BinaryOp::Add,
        right: Box::new(BoundExpr::IsNull {
          expr: Box::new(BoundExpr::Literal(Value::Int(1))),
          negated: true,
        }),
      }
    );
  }
  
  #[test]
  fn bind_rejects_non_finite_float_literals() {
    let s = Scope::default();
    for f in [f64::INFINITY, f64::NEG_INFINITY, f64::NAN] {
      assert_eq!(bind_expr(&flt(f), &s).unwrap_err(), EvalError::FloatOverflow);
    }
    assert!(bind_expr(&flt(f64::MAX), &s).is_ok());
  }
  
  #[test]
  fn bind_errors_propagate_from_nested_expressions() {
    let s = Scope::single("t", cols(&["a"])).unwrap();
    let missing = colref(None, "missing");
    let expected = EvalError::UnknownColumn { table: None, column: "missing".into() };
    
    assert_eq!(bind_expr(&un(UnaryOp::Not, missing.clone()), &s).unwrap_err(), expected);
    assert_eq!(bind_expr(&is_null(missing.clone(), false), &s).unwrap_err(), expected);
    assert_eq!(
      bind_expr(&bin(int(1), BinaryOp::Add, missing.clone()), &s).unwrap_err(),
      expected
    );
    assert_eq!(
      bind_expr(&bin(missing.clone(), BinaryOp::Add, int(1)), &s).unwrap_err(),
      expected
    );
  }
  
  #[test]
  fn binding_happens_before_short_circuiting() {
    assert_eq!(
      ev(bin(boo(false), BinaryOp::And, colref(None, "missing"))),
      Err(EvalError::UnknownColumn { table: None, column: "missing".into() })
    );
    assert_eq!(
      ev(bin(boo(true), BinaryOp::Or, flt(f64::INFINITY))),
      Err(EvalError::FloatOverflow)
    );
  }
  
  #[test]
  fn eval_const_literals_and_arithmetic() {
    assert_eq!(ev(int(7)), Ok(Value::Int(7)));
    assert_eq!(ev(txt("hi")), Ok(Value::Text("hi".into())));
    assert_eq!(
      ev(bin(int(1), BinaryOp::Add, bin(int(2), BinaryOp::Mul, int(3)))),
      Ok(Value::Int(7))
    );
  }
  
  #[test]
  fn eval_const_with_column_reference_fails() {
    assert_eq!(
      ev(colref(None, "a")),
      Err(EvalError::UnknownColumn { table: None, column: "a".into() })
    );
    assert_eq!(
      ev(colref(Some("t"), "a")),
      Err(EvalError::UnknownTable { table: "t".into() })
    );
    assert_eq!(
      ev(bin(int(1), BinaryOp::Add, colref(None, "a"))),
      Err(EvalError::UnknownColumn { table: None, column: "a".into() })
    );
  }
  
  #[test]
  fn eval_expr_reads_row_values() {
    let s = Scope::new(vec![st("a", &["x"]), st("b", &["y"])]).unwrap();
    let row = [Value::Int(10), Value::Int(3)];
    let e = bin(colref(Some("a"), "x"), BinaryOp::Sub, colref(Some("b"), "y"));
    assert_eq!(eval_expr(&e, &s, &row), Ok(Value::Int(7)));
  }
  
  #[test]
  fn eval_expr_returns_column_values_unchanged() {
    let s = Scope::single("t", cols(&["a", "b", "c", "d", "e"])).unwrap();
    let row = [
      Value::Int(1),
      Value::Text("x".into()),
      Value::Float(1.5),
      Value::Bool(true),
      Value::Null,
    ];
    for (i, name) in ["a", "b", "c", "d", "e"].iter().enumerate() {
      assert_eq!(eval_expr(&colref(None, name), &s, &row), Ok(row[i].clone()));
    }
  }
  
  #[test]
  fn column_out_of_bounds_is_an_error() {
    let e = BoundExpr::Column(5);
    assert_eq!(
      eval_bound(&e, &[Value::Int(1)]),
      Err(EvalError::ColumnIndexOutOfBounds { index: 5 })
    );
    assert_eq!(
      eval_bound(&e, &[]),
      Err(EvalError::ColumnIndexOutOfBounds { index: 5 })
    );
  }
  
  #[test]
  fn and_truth_table() {
    let t = Some(true);
    let f = Some(false);
    let n = None;
    let table = [
      (t, t, t), (t, f, f), (t, n, n),
      (f, t, f), (f, f, f), (f, n, f),
      (n, t, n), (n, f, f), (n, n, n),
    ];
    for (l, r, want) in table {
      assert_eq!(
        ev(bin(lit(tv(l)), BinaryOp::And, lit(tv(r)))),
        Ok(tv(want)),
        "{l:?} AND {r:?}"
      );
    }
  }
  
  #[test]
  fn or_truth_table() {
    let t = Some(true);
    let f = Some(false);
    let n = None;
    let table = [
      (t, t, t), (t, f, t), (t, n, t),
      (f, t, t), (f, f, f), (f, n, n),
      (n, t, t), (n, f, n), (n, n, n),
    ];
    for (l, r, want) in table {
      assert_eq!(
        ev(bin(lit(tv(l)), BinaryOp::Or, lit(tv(r)))),
        Ok(tv(want)),
        "{l:?} OR {r:?}"
      );
    }
  }
  
  #[test]
  fn not_truth_table() {
    assert_eq!(ev(un(UnaryOp::Not, boo(true))), Ok(Value::Bool(false)));
    assert_eq!(ev(un(UnaryOp::Not, boo(false))), Ok(Value::Bool(true)));
    assert_eq!(ev(un(UnaryOp::Not, null())), Ok(Value::Null));
  }
  
  #[test]
  fn double_negation() {
    assert_eq!(
      ev(un(UnaryOp::Not, un(UnaryOp::Not, boo(true)))),
      Ok(Value::Bool(true))
    );
    assert_eq!(
      ev(un(UnaryOp::Not, un(UnaryOp::Not, null()))),
      Ok(Value::Null)
    );
  }
  
  #[test]
  fn and_or_reject_non_boolean_operands() {
    let mismatch = |ty| EvalError::TypeMismatch { expected: "BOOLEAN", got: Some(ty) };
    
    assert_eq!(ev(bin(int(1), BinaryOp::And, boo(true))), Err(mismatch(DataType::Int)));
    assert_eq!(ev(bin(boo(true), BinaryOp::And, int(1))), Err(mismatch(DataType::Int)));
    assert_eq!(ev(bin(txt("x"), BinaryOp::Or, boo(false))), Err(mismatch(DataType::Text)));
    assert_eq!(ev(bin(boo(false), BinaryOp::Or, flt(1.0))), Err(mismatch(DataType::Float)));
    assert_eq!(ev(bin(null(), BinaryOp::And, int(1))), Err(mismatch(DataType::Int)));
    assert_eq!(ev(bin(null(), BinaryOp::Or, txt("x"))), Err(mismatch(DataType::Text)));
  }
  
  #[test]
  fn not_rejects_non_boolean() {
    assert_eq!(
      ev(un(UnaryOp::Not, int(1))),
      Err(EvalError::TypeMismatch { expected: "BOOLEAN", got: Some(DataType::Int) })
    );
    assert_eq!(
      ev(un(UnaryOp::Not, txt("x"))),
      Err(EvalError::TypeMismatch { expected: "BOOLEAN", got: Some(DataType::Text) })
    );
  }
  
  fn x_scope() -> Scope {
    Scope::single("t", cols(&["x"])).unwrap()
  }
  
  #[test]
  fn and_short_circuits_on_false_left() {
    let e = bin(
      bin(colref(None, "x"), BinaryOp::NotEq, int(0)),
      BinaryOp::And,
      bin(bin(int(10), BinaryOp::Div, colref(None, "x")), BinaryOp::Gt, int(1)),
    );
    let s = x_scope();
    assert_eq!(eval_expr(&e, &s, &[Value::Int(0)]), Ok(Value::Bool(false)));
    assert_eq!(eval_expr(&e, &s, &[Value::Int(5)]), Ok(Value::Bool(true)));
    assert_eq!(eval_expr(&e, &s, &[Value::Int(20)]), Ok(Value::Bool(false)));
  }
  
  #[test]
  fn or_short_circuits_on_true_left() {
    let e = bin(
      bin(colref(None, "x"), BinaryOp::Eq, int(0)),
      BinaryOp::Or,
      bin(bin(int(10), BinaryOp::Div, colref(None, "x")), BinaryOp::Gt, int(5)),
    );
    let s = x_scope();
    assert_eq!(eval_expr(&e, &s, &[Value::Int(0)]), Ok(Value::Bool(true)));
    assert_eq!(eval_expr(&e, &s, &[Value::Int(1)]), Ok(Value::Bool(true)));
    assert_eq!(eval_expr(&e, &s, &[Value::Int(5)]), Ok(Value::Bool(false)));
  }
  
  #[test]
  fn operand_order_matters_for_short_circuit() {
    let e = bin(
      bin(bin(int(10), BinaryOp::Div, colref(None, "x")), BinaryOp::Gt, int(1)),
      BinaryOp::And,
      bin(colref(None, "x"), BinaryOp::NotEq, int(0)),
    );
    assert_eq!(
      eval_expr(&e, &x_scope(), &[Value::Int(0)]),
      Err(EvalError::DivisionByZero)
    );
  }
  
  #[test]
  fn short_circuit_skips_right_side_errors() {
    let div0 = bin(int(1), BinaryOp::Div, int(0));
    assert_eq!(ev(bin(boo(false), BinaryOp::And, div0.clone())), Ok(Value::Bool(false)));
    assert_eq!(ev(bin(boo(true), BinaryOp::Or, div0.clone())), Ok(Value::Bool(true)));
    assert_eq!(ev(bin(boo(false), BinaryOp::And, int(1))), Ok(Value::Bool(false)));
    assert_eq!(ev(bin(boo(true), BinaryOp::Or, txt("x"))), Ok(Value::Bool(true)));
  }
  
  #[test]
  fn no_short_circuit_when_left_is_true_for_and_or_false_for_or() {
    let div0 = bin(int(1), BinaryOp::Div, int(0));
    assert_eq!(ev(bin(boo(true), BinaryOp::And, div0.clone())), Err(EvalError::DivisionByZero));
    assert_eq!(ev(bin(boo(false), BinaryOp::Or, div0.clone())), Err(EvalError::DivisionByZero));
  }
  
  #[test]
  fn null_left_does_not_short_circuit() {
    let div0 = bin(int(1), BinaryOp::Div, int(0));
    assert_eq!(ev(bin(null(), BinaryOp::And, div0.clone())), Err(EvalError::DivisionByZero));
    assert_eq!(ev(bin(null(), BinaryOp::Or, div0)), Err(EvalError::DivisionByZero));
  }
  
  #[test]
  fn left_side_errors_always_propagate() {
    let div0 = bin(int(1), BinaryOp::Div, int(0));
    assert_eq!(ev(bin(div0.clone(), BinaryOp::And, boo(false))), Err(EvalError::DivisionByZero));
    assert_eq!(ev(bin(div0, BinaryOp::Or, boo(true))), Err(EvalError::DivisionByZero));
  }
  
  #[test]
  fn is_null_on_every_value_kind() {
    let non_nulls = [int(0), flt(0.0), txt(""), boo(false)];
    assert_eq!(ev(is_null(null(), false)), Ok(Value::Bool(true)));
    assert_eq!(ev(is_null(null(), true)), Ok(Value::Bool(false)));
    for e in non_nulls {
      assert_eq!(ev(is_null(e.clone(), false)), Ok(Value::Bool(false)), "{e:?} IS NULL");
      assert_eq!(ev(is_null(e.clone(), true)), Ok(Value::Bool(true)), "{e:?} IS NOT NULL");
    }
  }
  
  #[test]
  fn is_null_on_columns_and_computed_nulls() {
    let s = Scope::single("t", cols(&["a", "b"])).unwrap();
    let row = [Value::Null, Value::Int(1)];
    assert_eq!(eval_expr(&is_null(colref(None, "a"), false), &s, &row), Ok(Value::Bool(true)));
    assert_eq!(eval_expr(&is_null(colref(None, "b"), false), &s, &row), Ok(Value::Bool(false)));
    assert_eq!(eval_expr(&is_null(colref(None, "a"), true), &s, &row), Ok(Value::Bool(false)));
    assert_eq!(eval_expr(&is_null(colref(None, "b"), true), &s, &row), Ok(Value::Bool(true)));
    
    assert_eq!(
      eval_expr(&is_null(bin(colref(None, "a"), BinaryOp::Add, int(1)), false), &s, &row),
      Ok(Value::Bool(true))
    );
  }
  
  #[test]
  fn is_null_never_returns_null_itself() {
    assert_eq!(ev(is_null(bin(null(), BinaryOp::Eq, null()), false)), Ok(Value::Bool(true)));
  }
  
  #[test]
  fn is_null_propagates_inner_errors() {
    assert_eq!(
      ev(is_null(bin(int(1), BinaryOp::Div, int(0)), false)),
      Err(EvalError::DivisionByZero)
    );
  }
  
  #[test]
  fn null_propagates_through_arithmetic() {
    let others = [int(3), flt(1.5), null()];
    for op in ARITH_OPS {
      for other in others.clone() {
        assert_eq!(ev(bin(null(), op, other.clone())), Ok(Value::Null), "NULL {op:?} {other:?}");
        assert_eq!(ev(bin(other.clone(), op, null())), Ok(Value::Null), "{other:?} {op:?} NULL");
      }
    }
  }
  
  #[test]
  fn null_propagates_through_comparisons() {
    let others = [int(3), flt(1.5), txt("a"), boo(true), null()];
    for op in CMP_OPS {
      for other in others.clone() {
        assert_eq!(ev(bin(null(), op, other.clone())), Ok(Value::Null), "NULL {op:?} {other:?}");
        assert_eq!(ev(bin(other.clone(), op, null())), Ok(Value::Null), "{other:?} {op:?} NULL");
      }
    }
  }
  
  #[test]
  fn null_wins_over_division_by_zero_and_type_mismatch() {
    assert_eq!(ev(bin(null(), BinaryOp::Div, int(0))), Ok(Value::Null));
    assert_eq!(ev(bin(int(1), BinaryOp::Mod, null())), Ok(Value::Null));
    assert_eq!(ev(bin(null(), BinaryOp::Add, txt("a"))), Ok(Value::Null));
    assert_eq!(ev(bin(null(), BinaryOp::Eq, txt("a"))), Ok(Value::Null));
  }
  
  #[test]
  fn negating_null_is_null() {
    assert_eq!(ev(un(UnaryOp::Neg, null())), Ok(Value::Null));
  }
  
  #[test]
  fn basic_integer_arithmetic() {
    assert_eq!(ev(bin(int(2), BinaryOp::Add, int(3))), Ok(Value::Int(5)));
    assert_eq!(ev(bin(int(2), BinaryOp::Sub, int(3))), Ok(Value::Int(-1)));
    assert_eq!(ev(bin(int(4), BinaryOp::Mul, int(-3))), Ok(Value::Int(-12)));
    assert_eq!(ev(bin(int(7), BinaryOp::Div, int(2))), Ok(Value::Int(3)));
    assert_eq!(ev(bin(int(-7), BinaryOp::Div, int(2))), Ok(Value::Int(-3)));
    assert_eq!(ev(bin(int(7), BinaryOp::Mod, int(3))), Ok(Value::Int(1)));
    assert_eq!(ev(bin(int(-7), BinaryOp::Mod, int(3))), Ok(Value::Int(-1)));
    assert_eq!(ev(bin(int(7), BinaryOp::Mod, int(-3))), Ok(Value::Int(1)));
  }
  
  #[test]
  fn integer_extremes_that_do_not_overflow() {
    assert_eq!(ev(bin(int(i64::MAX), BinaryOp::Add, int(0))), Ok(Value::Int(i64::MAX)));
    assert_eq!(ev(bin(int(i64::MAX), BinaryOp::Sub, int(1))), Ok(Value::Int(i64::MAX - 1)));
    assert_eq!(ev(bin(int(i64::MIN), BinaryOp::Add, int(1))), Ok(Value::Int(i64::MIN + 1)));
    assert_eq!(ev(bin(int(i64::MIN), BinaryOp::Div, int(1))), Ok(Value::Int(i64::MIN)));
    assert_eq!(ev(bin(int(i64::MIN), BinaryOp::Mod, int(1))), Ok(Value::Int(0)));
    assert_eq!(ev(bin(int(i64::MAX), BinaryOp::Mod, int(-1))), Ok(Value::Int(0)));
    assert_eq!(ev(un(UnaryOp::Neg, int(i64::MAX))), Ok(Value::Int(-i64::MAX)));
  }
  
  #[test]
  fn integer_overflow_is_detected() {
    let overflow = || Err(EvalError::IntegerOverflow);
    assert_eq!(ev(bin(int(i64::MAX), BinaryOp::Add, int(1))), overflow());
    assert_eq!(ev(bin(int(i64::MIN), BinaryOp::Sub, int(1))), overflow());
    assert_eq!(ev(bin(int(i64::MIN), BinaryOp::Mul, int(-1))), overflow());
    assert_eq!(ev(bin(int(-1), BinaryOp::Mul, int(i64::MIN))), overflow());
    assert_eq!(ev(bin(int(i64::MAX), BinaryOp::Mul, int(2))), overflow());
    assert_eq!(ev(un(UnaryOp::Neg, int(i64::MIN))), overflow());
    assert_eq!(ev(bin(int(i64::MIN), BinaryOp::Div, int(-1))), overflow());
    assert_eq!(ev(bin(int(i64::MIN), BinaryOp::Mod, int(-1))), overflow());
  }
  
  #[test]
  fn integer_division_and_modulo_by_zero() {
    assert_eq!(ev(bin(int(1), BinaryOp::Div, int(0))), Err(EvalError::DivisionByZero));
    assert_eq!(ev(bin(int(1), BinaryOp::Mod, int(0))), Err(EvalError::DivisionByZero));
    assert_eq!(ev(bin(int(0), BinaryOp::Div, int(0))), Err(EvalError::DivisionByZero));
    assert_eq!(ev(bin(int(i64::MIN), BinaryOp::Div, int(0))), Err(EvalError::DivisionByZero));
  }
  
  #[test]
  fn basic_float_arithmetic() {
    assert_eq!(ev(bin(flt(1.5), BinaryOp::Add, flt(2.25))), Ok(Value::Float(3.75)));
    assert_eq!(ev(bin(flt(1.5), BinaryOp::Sub, flt(2.0))), Ok(Value::Float(-0.5)));
    assert_eq!(ev(bin(flt(1.5), BinaryOp::Mul, flt(2.0))), Ok(Value::Float(3.0)));
    assert_eq!(ev(bin(flt(7.5), BinaryOp::Div, flt(2.0))), Ok(Value::Float(3.75)));
    assert_eq!(ev(bin(flt(5.5), BinaryOp::Mod, flt(2.0))), Ok(Value::Float(1.5)));
    assert_eq!(ev(un(UnaryOp::Neg, flt(2.5))), Ok(Value::Float(-2.5)));
  }
  
  #[test]
  fn float_division_and_modulo_by_zero() {
    assert_eq!(ev(bin(flt(1.0), BinaryOp::Div, flt(0.0))), Err(EvalError::DivisionByZero));
    assert_eq!(ev(bin(flt(1.0), BinaryOp::Div, flt(-0.0))), Err(EvalError::DivisionByZero));
    assert_eq!(ev(bin(flt(1.0), BinaryOp::Mod, flt(0.0))), Err(EvalError::DivisionByZero));
    assert_eq!(ev(bin(flt(0.0), BinaryOp::Div, flt(0.0))), Err(EvalError::DivisionByZero));
    assert_eq!(ev(bin(int(1), BinaryOp::Div, flt(0.0))), Err(EvalError::DivisionByZero));
    assert_eq!(ev(bin(flt(1.0), BinaryOp::Div, int(0))), Err(EvalError::DivisionByZero));
    assert_eq!(ev(bin(flt(1.0), BinaryOp::Mod, int(0))), Err(EvalError::DivisionByZero));
  }
  
  #[test]
  fn float_overflow_is_detected() {
    let overflow = || Err(EvalError::FloatOverflow);
    assert_eq!(ev(bin(flt(f64::MAX), BinaryOp::Mul, flt(2.0))), overflow());
    assert_eq!(ev(bin(flt(f64::MAX), BinaryOp::Add, flt(f64::MAX))), overflow());
    assert_eq!(ev(bin(flt(f64::MIN), BinaryOp::Sub, flt(f64::MAX))), overflow());
    assert_eq!(ev(bin(flt(f64::MAX), BinaryOp::Div, flt(0.5))), overflow());
    assert_eq!(ev(bin(flt(-f64::MAX), BinaryOp::Mul, flt(2.0))), overflow());
  }
  
  #[test]
  fn float_edge_cases_that_stay_finite() {
    assert_eq!(ev(bin(flt(f64::MAX), BinaryOp::Add, flt(0.0))), Ok(Value::Float(f64::MAX)));
    assert_eq!(ev(bin(flt(f64::MAX), BinaryOp::Mul, flt(0.5))), Ok(Value::Float(f64::MAX * 0.5)));
    assert_eq!(
      ev(bin(flt(f64::MIN_POSITIVE), BinaryOp::Mul, flt(0.0))),
      Ok(Value::Float(0.0))
    );
    assert_eq!(ev(un(UnaryOp::Neg, flt(f64::MAX))), Ok(Value::Float(-f64::MAX)));
  }
  
  #[test]
  fn non_finite_values_arriving_from_rows_are_rejected_by_arithmetic() {
    let col = || Box::new(BoundExpr::Column(0));
    let one = || Box::new(BoundExpr::Literal(Value::Int(1)));
    for bad in [f64::INFINITY, f64::NEG_INFINITY, f64::NAN] {
      let row = [Value::Float(bad)];
      let add = BoundExpr::Binary { left: col(), op: BinaryOp::Add, right: one() };
      assert_eq!(eval_bound(&add, &row), Err(EvalError::FloatOverflow), "{bad}");
    }
    let neg = BoundExpr::Unary { op: UnaryOp::Neg, expr: col() };
    assert_eq!(eval_bound(&neg, &[Value::Float(f64::INFINITY)]), Err(EvalError::FloatOverflow));
    assert_eq!(eval_bound(&neg, &[Value::Float(f64::NAN)]), Err(EvalError::FloatOverflow));
  } 
  
  #[test]
  fn mixed_int_float_arithmetic_promotes_to_float() {
    assert_eq!(ev(bin(int(1), BinaryOp::Add, flt(1.5))), Ok(Value::Float(2.5)));
    assert_eq!(ev(bin(flt(1.5), BinaryOp::Add, int(1))), Ok(Value::Float(2.5)));
    assert_eq!(ev(bin(int(3), BinaryOp::Mul, flt(0.5))), Ok(Value::Float(1.5)));
    assert_eq!(ev(bin(flt(7.0), BinaryOp::Div, int(2))), Ok(Value::Float(3.5)));
    assert_eq!(ev(bin(int(7), BinaryOp::Div, flt(2.0))), Ok(Value::Float(3.5)));
    assert_eq!(ev(bin(int(7), BinaryOp::Mod, flt(2.5))), Ok(Value::Float(2.0)));
    assert_eq!(ev(bin(int(1), BinaryOp::Sub, flt(0.5))), Ok(Value::Float(0.5)));
  }
  
  #[test]
  fn mixed_comparisons_promote_to_float() {
    assert_eq!(ev(bin(int(1), BinaryOp::Eq, flt(1.0))), Ok(Value::Bool(true)));
    assert_eq!(ev(bin(flt(1.0), BinaryOp::Eq, int(1))), Ok(Value::Bool(true)));
    assert_eq!(ev(bin(int(1), BinaryOp::Lt, flt(1.5))), Ok(Value::Bool(true)));
    assert_eq!(ev(bin(flt(1.5), BinaryOp::Gt, int(1))), Ok(Value::Bool(true)));
    assert_eq!(ev(bin(int(2), BinaryOp::LtEq, flt(1.5))), Ok(Value::Bool(false)));
    assert_eq!(ev(bin(flt(2.0), BinaryOp::GtEq, int(2))), Ok(Value::Bool(true)));
    assert_eq!(ev(bin(int(1), BinaryOp::NotEq, flt(1.0))), Ok(Value::Bool(false)));
  }
  
  #[test]
  fn arithmetic_type_mismatch_reports_the_offending_operand() {
    let numeric = |ty| EvalError::TypeMismatch { expected: "numeric", got: Some(ty) };
    
    for op in ARITH_OPS {
      assert_eq!(ev(bin(txt("a"), op, int(1))), Err(numeric(DataType::Text)), "{op:?}");
      assert_eq!(ev(bin(int(1), op, txt("a"))), Err(numeric(DataType::Text)), "{op:?}");
      assert_eq!(ev(bin(boo(true), op, int(1))), Err(numeric(DataType::Bool)), "{op:?}");
      assert_eq!(ev(bin(int(1), op, boo(true))), Err(numeric(DataType::Bool)), "{op:?}");
      assert_eq!(ev(bin(flt(1.0), op, txt("a"))), Err(numeric(DataType::Text)), "{op:?}");
      assert_eq!(ev(bin(txt("a"), op, flt(1.0))), Err(numeric(DataType::Text)), "{op:?}");
      assert_eq!(ev(bin(flt(1.0), op, boo(false))), Err(numeric(DataType::Bool)), "{op:?}");
    }
  }
  
  #[test]
  fn arithmetic_with_two_bad_operands_reports_the_left_one() {
    let numeric = |ty| EvalError::TypeMismatch { expected: "numeric", got: Some(ty) };
    assert_eq!(ev(bin(txt("a"), BinaryOp::Add, boo(true))), Err(numeric(DataType::Text)));
    assert_eq!(ev(bin(boo(true), BinaryOp::Add, txt("a"))), Err(numeric(DataType::Bool)));
    assert_eq!(ev(bin(txt("a"), BinaryOp::Add, txt("b"))), Err(numeric(DataType::Text)));
    assert_eq!(ev(bin(boo(true), BinaryOp::Mul, boo(false))), Err(numeric(DataType::Bool)));
  }
  
  #[test]
  fn unary_neg_type_mismatch() {
    assert_eq!(
      ev(un(UnaryOp::Neg, txt("a"))),
      Err(EvalError::TypeMismatch { expected: "INTEGER or FLOAT", got: Some(DataType::Text) })
    );
    assert_eq!(
      ev(un(UnaryOp::Neg, boo(true))),
      Err(EvalError::TypeMismatch { expected: "INTEGER or FLOAT", got: Some(DataType::Bool) })
    );
  }
  
  #[test]
  fn integer_comparisons() {
    for (op, l, r, want) in [
      (BinaryOp::Eq, 1, 1, true),
      (BinaryOp::Eq, 1, 2, false),
      (BinaryOp::NotEq, 1, 2, true),
      (BinaryOp::NotEq, 2, 2, false),
      (BinaryOp::Lt, 1, 2, true),
      (BinaryOp::Lt, 2, 2, false),
      (BinaryOp::LtEq, 2, 2, true),
      (BinaryOp::LtEq, 3, 2, false),
      (BinaryOp::Gt, 3, 2, true),
      (BinaryOp::Gt, 2, 2, false),
      (BinaryOp::GtEq, 2, 2, true),
      (BinaryOp::GtEq, 1, 2, false),
    ] {
      assert_eq!(ev(bin(int(l), op, int(r))), Ok(Value::Bool(want)), "{l} {op:?} {r}");
    }
    assert_eq!(ev(bin(int(i64::MIN), BinaryOp::Lt, int(i64::MAX))), Ok(Value::Bool(true)));
    assert_eq!(ev(bin(int(-1), BinaryOp::Lt, int(0))), Ok(Value::Bool(true)));
  }
  
  #[test]
  fn float_comparisons() {
    assert_eq!(ev(bin(flt(1.5), BinaryOp::Lt, flt(2.5))), Ok(Value::Bool(true)));
    assert_eq!(ev(bin(flt(1.5), BinaryOp::Eq, flt(1.5))), Ok(Value::Bool(true)));
    assert_eq!(ev(bin(flt(-0.0), BinaryOp::Eq, flt(0.0))), Ok(Value::Bool(true)));
    assert_eq!(ev(bin(flt(2.5), BinaryOp::GtEq, flt(2.5))), Ok(Value::Bool(true)));
    assert_eq!(ev(bin(flt(2.5), BinaryOp::Gt, flt(2.5))), Ok(Value::Bool(false)));
    assert_eq!(ev(bin(flt(-1.0), BinaryOp::LtEq, flt(-2.0))), Ok(Value::Bool(false)));
  }
  
  #[test]
  fn nan_from_a_row_follows_ieee_comparison_rules() {
    let nan_row = [Value::Float(f64::NAN)];
    let cmp = |op| {
      let e = BoundExpr::Binary {
        left: Box::new(BoundExpr::Column(0)),
        op,
        right: Box::new(BoundExpr::Literal(Value::Float(1.0))),
      };
      eval_bound(&e, &nan_row)
    };
    assert_eq!(cmp(BinaryOp::Eq), Ok(Value::Bool(false)));
    assert_eq!(cmp(BinaryOp::NotEq), Ok(Value::Bool(true)));
    assert_eq!(cmp(BinaryOp::Lt), Ok(Value::Bool(false)));
    assert_eq!(cmp(BinaryOp::LtEq), Ok(Value::Bool(false)));
    assert_eq!(cmp(BinaryOp::Gt), Ok(Value::Bool(false)));
    assert_eq!(cmp(BinaryOp::GtEq), Ok(Value::Bool(false)));
  }
  
  #[test]
  fn text_comparisons_are_bytewise_lexicographic() {
    assert_eq!(ev(bin(txt("a"), BinaryOp::Lt, txt("b"))), Ok(Value::Bool(true)));
    assert_eq!(ev(bin(txt("abc"), BinaryOp::Lt, txt("abd"))), Ok(Value::Bool(true)));
    assert_eq!(ev(bin(txt("ab"), BinaryOp::Lt, txt("abc"))), Ok(Value::Bool(true)));
    assert_eq!(ev(bin(txt(""), BinaryOp::Lt, txt("a"))), Ok(Value::Bool(true)));
    assert_eq!(ev(bin(txt("a"), BinaryOp::Eq, txt("a"))), Ok(Value::Bool(true)));
    assert_eq!(ev(bin(txt("a"), BinaryOp::Eq, txt("A"))), Ok(Value::Bool(false)));
    assert_eq!(ev(bin(txt("B"), BinaryOp::Lt, txt("a"))), Ok(Value::Bool(true))); // 'B' < 'a'
    assert_eq!(ev(bin(txt("a"), BinaryOp::NotEq, txt("b"))), Ok(Value::Bool(true)));
    assert_eq!(ev(bin(txt("b"), BinaryOp::GtEq, txt("a"))), Ok(Value::Bool(true)));
  }
  
  #[test]
  fn bool_comparisons_order_false_before_true() {
    assert_eq!(ev(bin(boo(false), BinaryOp::Lt, boo(true))), Ok(Value::Bool(true)));
    assert_eq!(ev(bin(boo(true), BinaryOp::Gt, boo(false))), Ok(Value::Bool(true)));
    assert_eq!(ev(bin(boo(true), BinaryOp::Eq, boo(true))), Ok(Value::Bool(true)));
    assert_eq!(ev(bin(boo(true), BinaryOp::NotEq, boo(false))), Ok(Value::Bool(true)));
    assert_eq!(ev(bin(boo(true), BinaryOp::LtEq, boo(false))), Ok(Value::Bool(false)));
    assert_eq!(ev(bin(boo(false), BinaryOp::GtEq, boo(false))), Ok(Value::Bool(true)));
  }
  
  #[test]
  fn comparison_type_mismatch_for_every_incompatible_pair() {
    let samples: Vec<(Expr, DataType)> = vec![
      (int(1), DataType::Int),
      (flt(1.0), DataType::Float),
      (txt("a"), DataType::Text),
      (boo(true), DataType::Bool),
    ];
    let compatible = |a: DataType, b: DataType| {
      a == b
        || matches!(
          (a, b),
          (DataType::Int, DataType::Float) | (DataType::Float, DataType::Int)
        )
    };
    
    for op in CMP_OPS {
      for (le, lt) in &samples {
        for (re, rt) in &samples {
          let got = ev(bin(le.clone(), op, re.clone()));
          if compatible(*lt, *rt) {
            assert!(matches!(got, Ok(Value::Bool(_))), "{lt} {op:?} {rt}: {got:?}");
          } else {
            assert_eq!(
              got,
              Err(EvalError::ComparisonTypeMismatch { left: *lt, right: *rt }),
              "{lt} {op:?} {rt}"
            );
          }
        }
      }
    }
  }
  
  #[test]
  fn predicate_true_false_null() {
    let s = Scope::single("t", cols(&["b"])).unwrap();
    let bound = bind_expr(&colref(None, "b"), &s).unwrap();
    assert_eq!(eval_predicate(&bound, &[Value::Bool(true)]), Ok(true));
    assert_eq!(eval_predicate(&bound, &[Value::Bool(false)]), Ok(false));
    assert_eq!(eval_predicate(&bound, &[Value::Null]), Ok(false));
  }
  
  #[test]
  fn predicate_rejects_non_boolean_results() {
    let cases = [
      (int(1), DataType::Int),
      (flt(1.0), DataType::Float),
      (txt("x"), DataType::Text),
    ];
    for (e, ty) in cases {
      let bound = bind_expr(&e, &Scope::default()).unwrap();
      assert_eq!(
        eval_predicate(&bound, &[]),
        Err(EvalError::TypeMismatch { expected: "BOOLEAN", got: Some(ty) })
      );
    }
  }
  
  #[test]
  fn predicate_propagates_eval_errors() {
    let bound = bind_expr(&bin(int(1), BinaryOp::Div, int(0)), &Scope::default()).unwrap();
    assert_eq!(eval_predicate(&bound, &[]), Err(EvalError::DivisionByZero));
  }
  
  #[test]
  fn predicate_on_comparison_with_null_is_false() {
    let s = Scope::single("t", cols(&["a"])).unwrap();
    let bound = bind_expr(&bin(colref(None, "a"), BinaryOp::Eq, int(1)), &s).unwrap();
    assert_eq!(eval_predicate(&bound, &[Value::Int(1)]), Ok(true));
    assert_eq!(eval_predicate(&bound, &[Value::Int(2)]), Ok(false));
    assert_eq!(eval_predicate(&bound, &[Value::Null]), Ok(false));
  }
  
  #[test]
  fn bound_expression_can_be_reused_across_rows() {
    let s = Scope::single("t", cols(&["a"])).unwrap();
    let bound = bind_expr(&bin(colref(None, "a"), BinaryOp::Gt, int(2)), &s).unwrap();
    let hits: Vec<bool> = (0..5)
      .map(|n| eval_predicate(&bound, &[Value::Int(n)]).unwrap())
      .collect();
    assert_eq!(hits, vec![false, false, false, true, true]);
  }
  
  #[test]
  fn coerce_null_to_anything() {
    for ty in [DataType::Int, DataType::Text, DataType::Float, DataType::Bool] {
      assert_eq!(coerce(Value::Null, ty), Ok(Value::Null));
    }
  }
  
  #[test]
  fn coerce_identity_conversions() {
    assert_eq!(coerce(Value::Int(1), DataType::Int), Ok(Value::Int(1)));
    assert_eq!(coerce(Value::Float(1.5), DataType::Float), Ok(Value::Float(1.5)));
    assert_eq!(coerce(Value::Text("a".into()), DataType::Text), Ok(Value::Text("a".into())));
    assert_eq!(coerce(Value::Bool(true), DataType::Bool), Ok(Value::Bool(true)));
  }
  
  #[test]
  fn coerce_int_widens_to_float() {
    assert_eq!(coerce(Value::Int(3), DataType::Float), Ok(Value::Float(3.0)));
    assert_eq!(coerce(Value::Int(-3), DataType::Float), Ok(Value::Float(-3.0)));
    assert_eq!(coerce(Value::Int(i64::MAX), DataType::Float), Ok(Value::Float(i64::MAX as f64)));
  }
  
  #[test]
  fn coerce_rejects_everything_else() {
    let err = |expected, got| Err(EvalError::TypeMismatch { expected, got: Some(got) });
    assert_eq!(coerce(Value::Float(1.0), DataType::Int), err("INTEGER", DataType::Float));
    assert_eq!(coerce(Value::Text("1".into()), DataType::Int), err("INTEGER", DataType::Text));
    assert_eq!(coerce(Value::Bool(true), DataType::Int), err("INTEGER", DataType::Bool));
    assert_eq!(coerce(Value::Int(1), DataType::Text), err("TEXT", DataType::Int));
    assert_eq!(coerce(Value::Float(1.0), DataType::Text), err("TEXT", DataType::Float));
    assert_eq!(coerce(Value::Bool(true), DataType::Text), err("TEXT", DataType::Bool));
    assert_eq!(coerce(Value::Text("1".into()), DataType::Float), err("FLOAT", DataType::Text));
    assert_eq!(coerce(Value::Bool(true), DataType::Float), err("FLOAT", DataType::Bool));
    assert_eq!(coerce(Value::Int(1), DataType::Bool), err("BOOLEAN", DataType::Int));
    assert_eq!(coerce(Value::Float(1.0), DataType::Bool), err("BOOLEAN", DataType::Float));
    assert_eq!(coerce(Value::Text("t".into()), DataType::Bool), err("BOOLEAN", DataType::Text));
  }
  
  #[test]
  fn nested_expression_with_columns_from_multiple_tables() {
    let s = Scope::new(vec![st("a", &["price"]), st("b", &["qty"])]).unwrap();
    let e = bin(
      bin(
        bin(colref(Some("a"), "price"), BinaryOp::Mul, colref(Some("b"), "qty")),
        BinaryOp::Gt,
        int(100),
      ),
      BinaryOp::And,
      is_null(colref(Some("b"), "qty"), true),
    );
    let bound = bind_expr(&e, &s).unwrap();
    
    assert_eq!(eval_predicate(&bound, &[Value::Int(30), Value::Int(4)]), Ok(true));
    assert_eq!(eval_predicate(&bound, &[Value::Int(30), Value::Int(3)]), Ok(false));
    assert_eq!(eval_predicate(&bound, &[Value::Int(30), Value::Null]), Ok(false));
  }
  
  #[test]
  fn three_valued_logic_flows_through_where_style_predicates() {
    let s = Scope::single("t", cols(&["a"])).unwrap();
    let e = un(UnaryOp::Not, bin(colref(None, "a"), BinaryOp::Eq, int(1)));
    let bound = bind_expr(&e, &s).unwrap();
    assert_eq!(eval_predicate(&bound, &[Value::Int(1)]), Ok(false));
    assert_eq!(eval_predicate(&bound, &[Value::Int(2)]), Ok(true));
    assert_eq!(eval_predicate(&bound, &[Value::Null]), Ok(false));
  }
}
