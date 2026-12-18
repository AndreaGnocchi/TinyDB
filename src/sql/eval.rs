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
    BoundExpr::Column(idx) => {
      debug_assert!(
        *idx < row.len(),
        "bound column index {idx} out of bounds for row of len {}",
        row.len()
      );
      row
        .get(*idx)
        .cloned()
        .ok_or(EvalError::ColumnIndexOutOfBounds { index: *idx })
    }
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
