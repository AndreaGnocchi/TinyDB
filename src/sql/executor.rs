use std::{cmp::Ordering, error::Error, fmt};

use crate::{sql::{ast::{Assignment, CreateTableStmt, DeleteStmt, DropTableStmt, Expr, InsertStmt, OrderByItem, SelectItem, SelectStmt, Statement, TableRef, UpdateStmt}, eval::{BoundExpr, EvalError, Scope, ScopeTable, bind_expr, coerce, eval_bound, eval_const, eval_predicate}, parser::{ParseError, Parser}}, storage::paging::buffer_pool::{BufferPool, PoolError}, tables::{catalog::{self, CatalogError}, schema::{Schema, SchemaError}, table::{Table, TableError}, value::{DataType, Value}}};

#[derive(Debug, Clone, PartialEq)]
pub enum QueryResult {
  Rows {
    columns: Vec<String>,
    rows: Vec<Vec<Value>>,
  },
  Affected(u64),
  Ok,
}

#[derive(Debug)]
pub enum ExecError {
  Parse(ParseError),
  Eval(EvalError),
  Table(TableError),
  Catalog(CatalogError),
  Schema(SchemaError),
  Pool(PoolError),
  AlreadyInTransaction,
  NoActiveTransaction,
  ColumnCountMismatch { expected: usize, got: usize },
  DuplicateColumn(String),
  PrimaryKeyUpdateNotSupported,
  Unsupported(String),
}

impl  fmt::Display for ExecError {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    match self {
      ExecError::Parse(e) => write!(f, "{e}"),
      ExecError::Eval(e) => write!(f, "{e}"),
      ExecError::Table(e) => write!(f, "{e}"),
      ExecError::Catalog(e) => write!(f, "{e}"),
      ExecError::Schema(e) => write!(f, "{e}"),
      ExecError::Pool(e) => write!(f, "{e}"),
      ExecError::AlreadyInTransaction => write!(f, "transaction is already active"),
      ExecError::NoActiveTransaction => write!(f, "no active transaction"),
      ExecError::ColumnCountMismatch { expected, got } => {
        write!(f, "column count mismatch: expected {expected}, got {got}")
      }
      ExecError::DuplicateColumn(col) => write!(f, "duplicate column '{col}' in INSERT"),
      ExecError::PrimaryKeyUpdateNotSupported => {
        write!(f, "updating primary key columns is not supported")
      }
      ExecError::Unsupported(msg) => write!(f, "unsupported operation: {msg}"),
    }
  }
}

impl Error for ExecError {
  fn source(&self) -> Option<&(dyn Error + 'static)> {
    match self {
      ExecError::Parse(e) => Some(e),
      ExecError::Eval(e) => Some(e),
      ExecError::Table(e) => Some(e),
      ExecError::Catalog(e) => Some(e),
      ExecError::Schema(e) => Some(e),
      ExecError::Pool(e) => Some(e),
      _ => None,
    }
  }
}

impl From<ParseError> for ExecError {
  fn from(e: ParseError) -> Self {
    Self::Parse(e)
  }
}

impl From<EvalError> for ExecError {
  fn from(e: EvalError) -> Self {
    Self::Eval(e)
  }
}

impl From<TableError> for ExecError {
  fn from(e: TableError) -> Self {
    Self::Table(e)
  }
}

impl From<CatalogError> for ExecError {
  fn from(e: CatalogError) -> Self {
    Self::Catalog(e)
  }
}

impl From<SchemaError> for ExecError {
  fn from(e: SchemaError) -> Self {
    Self::Schema(e)
  }
}

impl From<PoolError> for ExecError {
  fn from(e: PoolError) -> Self {
    Self::Pool(e)
  }
}

pub type Result<T> = std::result::Result<T, ExecError>;

struct Target {
  name: String,
  table: Table,
  scope: Scope,
}

impl Target {
  fn open(pool: &mut BufferPool, name: &str) -> Result<Self> {
    let table = Table::open(pool, name)?;
    let cols = table.schema().columns().iter().map(|c| c.name.clone()).collect();
    let scope = Scope::single(name, cols)?;
    
    Ok(Self { name: name.to_owned(), table, scope })
  }

  fn column_idx(&self, col: &str) -> Result<usize> {
    self.table.schema().column_index(col).ok_or_else(|| {
      ExecError::from(EvalError::UnknownColumn {
        table: Some(self.name.clone()),
        column: col.to_owned(),
      })
    })
  }

  fn bind_where(&self, w: &Option<Expr>) -> Result<Option<BoundExpr>> {
    Ok(w.as_ref().map(|e| bind_expr(e, &self.scope)).transpose()?)
  }

  fn matching_rows(&self, pool: &mut BufferPool, pred: &Option<BoundExpr>) -> Result<Vec<Vec<Value>>> {
    filter_rows(self.table.scan(pool)?, pred)
  }
}

fn filter_rows(rows: Vec<Vec<Value>>, pred: &Option<BoundExpr>) -> Result<Vec<Vec<Value>>> {
  let Some(pred) = pred else { return Ok(rows) };
  let mut kept = Vec::with_capacity(rows.len());
  for row in rows {
    if eval_predicate(pred, &row)? {
      kept.push(row);
    }
  }
  
  Ok(kept)
}

struct Setter {
  idx: usize,
  ty: DataType,
  is_pk: bool,
  expr: BoundExpr
}

impl Setter {
  fn apply(&self, old: &[Value], new: &mut [Value]) -> Result<()> {
    let v = coerce(eval_bound(&self.expr, old)?, self.ty)?;
    if self.is_pk && v != old[self.idx] {
      return Err(ExecError::PrimaryKeyUpdateNotSupported);
    }
    new[self.idx] = v;
    
    Ok(())
  }
}

pub struct Engine {
  pool: BufferPool,
}

impl Engine {
  pub fn new(pool: BufferPool) -> Self {
    Self { pool }
  }

  pub fn execute_sql(&mut self, sql: &str) -> Result<Vec<QueryResult>> {
    let statements = Parser::parse_str(sql)?;
    let mut results = Vec::with_capacity(statements.len());

    for stmt in statements {
      results.push(self.execute(stmt)?);
    }

    Ok(results)
  }

  pub fn execute(&mut self, stmt: Statement) -> Result<QueryResult> {
    match stmt {
      Statement::Begin => {
        if self.pool.in_transaction() {
          return Err(ExecError::AlreadyInTransaction);
        }
        self.pool.begin()?;
        Ok(QueryResult::Ok)
      }
      Statement::Commit => {
        if !self.pool.in_transaction() {
          return Err(ExecError::NoActiveTransaction);
        }

        if let Err(e) = self.pool.commit() {
          let _ = self.pool.rollback();
          return Err(e.into());
        }
        
        Ok(QueryResult::Ok)
      } 
      Statement::Rollback => {
        if !self.pool.in_transaction() {
          return Err(ExecError::NoActiveTransaction);
        }

        self.pool.rollback()?;

        Ok(QueryResult::Ok)
      }
      other => self.execute_in_tx_wrapper(other),
    }
  }
  
  fn execute_in_tx_wrapper(&mut self, stmt: Statement) -> Result<QueryResult> {
    let autocommit = !self.pool.in_transaction();
    if autocommit {
      self.pool.begin()?;
    }

    let result = self.execute_statement_body(stmt);

    match result {
      Ok(res) if !autocommit => Ok(res),
      Ok(res) => match self.pool.commit() {
        Ok(()) => Ok(res),
        Err(e) => { let _ = self.pool.rollback(); Err(e.into()) }
      },
      Err(e) => { let _ = self.pool.rollback(); Err(e) }
    }
  }

  fn execute_statement_body(&mut self, stmt: Statement) -> Result<QueryResult> {
    match stmt {
      Statement::CreateTable(s) => self.exec_create_table(s),
      Statement::DropTable(s) => self.exec_drop_table(s),
      Statement::Insert(s) => self.exec_insert(s),
      Statement::Update(s) => self.exec_update(s),
      Statement::Delete(s) => self.exec_delete(s),
      Statement::Select(s) => self.exec_select(s),
      Statement::Begin | Statement::Commit | Statement::Rollback => unreachable!(),
    }
  }

  fn exec_create_table(&mut self, stmt: CreateTableStmt) -> Result<QueryResult> {
    let schema = Schema::new(stmt.columns)?;

    match catalog::create_table(&mut self.pool, &stmt.table, schema) {
      Ok(_) => Ok(QueryResult::Ok),
      Err(CatalogError::TableExists { .. }) if stmt.if_not_exists => Ok(QueryResult::Ok),
      Err(e) => Err(e.into()),
    }
  }

  fn exec_drop_table(&mut self, stmt: DropTableStmt)-> Result<QueryResult> {
    match catalog::drop_table(&mut self.pool, &stmt.table) {
      Ok(_) => Ok(QueryResult::Ok),
      Err(CatalogError::TableNotFound { .. }) if stmt.if_exists => Ok(QueryResult::Ok),
      Err(e) => Err(e.into()),
    }
  }

  fn exec_insert(&mut self, stmt: InsertStmt) -> Result<QueryResult> {
    let t = Target::open(&mut self.pool, &stmt.table)?;
    let schema = t.table.schema();

    let targets: Vec<usize> = match &stmt.columns {
      None => (0..schema.columns().len()).collect(),
      Some(names) => {
        let mut idxs: Vec<usize> = Vec::with_capacity(names.len());
        for n in names {
          let i = t.column_idx(n)?;
          if idxs.contains(&i) {
            return Err(ExecError::DuplicateColumn(n.clone()));
          }
          idxs.push(i);
        }
        idxs
      }
    };

    let mut rows = Vec::with_capacity(stmt.rows.len());
    for exprs in &stmt.rows {
      if exprs.len() != targets.len() {
        return Err(ExecError::ColumnCountMismatch { expected: targets.len(), got: exprs.len() });
      }
      let mut row = vec![Value::Null; schema.columns().len()];
      for (expr, &i) in exprs.iter().zip(&targets) {
        row[i] = coerce(eval_const(expr)?, schema.columns()[i].ty)?;
      }
      rows.push(row);
    }

    for row in &rows {
      t.table.insert(&mut self.pool, row)?;
    }
    
    Ok(QueryResult::Affected(rows.len() as u64))
  }
  
  fn exec_update(&mut self, stmt: UpdateStmt) -> Result<QueryResult> {
    let t = Target::open(&mut self.pool, &stmt.table)?;
    let pk = t.table.schema().pk_index();
    let pred = t.bind_where(&stmt.where_clause)?;

    let mut setters = Vec::with_capacity(stmt.assignments.len());
    for Assignment { column, value } in &stmt.assignments {
      let idx = t.column_idx(column)?;
      let col = &t.table.schema().columns()[idx];
      setters.push(Setter { idx, ty: col.ty, is_pk: col.primary_key, expr: bind_expr(value, &t.scope)? });
    }

    let updates = t.matching_rows(&mut self.pool, &pred)?
      .into_iter()
      .map(|old| -> Result<(Value, Vec<Value>)> {
        let mut new = old.clone();
        for s in &setters {
          s.apply(&old, &mut new)?;
        }
        Ok((old[pk].clone(), new))
      })
      .collect::<Result<Vec<_>>>()?;

    for (key, new) in &updates {
      t.table.update(&mut self.pool, key, new)?;
    }
    
    Ok(QueryResult::Affected(updates.len() as u64))
  }

  fn exec_delete(&mut self, stmt: DeleteStmt) -> Result<QueryResult> {
    let t = Target::open(&mut self.pool, &stmt.table)?;
    let pk = t.table.schema().pk_index();
    let pred = t.bind_where(&stmt.where_clause)?;

    let keys: Vec<Value> = t.matching_rows(&mut self.pool, &pred)?
      .into_iter()
      .map(|row| row[pk].clone())
      .collect();

    for key in &keys {
      t.table.delete(&mut self.pool, key)?;
    }
    
    Ok(QueryResult::Affected(keys.len() as u64))
  }
  
  fn exec_select(&mut self, stmt: SelectStmt) -> Result<QueryResult> {
    let mut sources = vec![load_source(&mut self.pool, &stmt.from)?];
    for j in &stmt.joins {
      sources.push(load_source(&mut self.pool, &j.table)?);
    }

    let scope = scope_of(&sources)?;
    let on_exprs = stmt.joins.iter().enumerate()
      .map(|(i, j)| -> Result<BoundExpr> {
        Ok(bind_expr(&j.on, &scope_of(&sources[..=i + 1])?)?)
      })
      .collect::<Result<Vec<_>>>()?;
    let where_bound = stmt.where_clause.as_ref().map(|e| bind_expr(e, &scope)).transpose()?;
    let mut order = Vec::with_capacity(stmt.order_by.len());
    for OrderByItem { expr, descending } in &stmt.order_by {
      if matches!(expr, Expr::Literal(Value::Int(_))) {
        return Err(ExecError::Unsupported("ORDER BY ordinal integer literals are not supported".into()));
      }
      order.push((bind_expr(expr, &scope)?, *descending));
    }
    let (columns, projs) = bind_projection(&stmt.projection, &sources, &scope)?;

    let mut rows = std::mem::take(&mut sources[0].rows);
    for (i, on) in on_exprs.iter().enumerate() {
      rows = nested_loop_join(rows, &sources[i + 1].rows, on)?;
    }
    rows = filter_rows(rows, &where_bound)?;
    if !order.is_empty() {
      rows = sort_rows(rows, &order)?;
    }
    if let Some(n) = stmt.limit {
      rows.truncate(n as usize);
    }
    let rows = rows.iter().map(|r| project_row(&projs, r)).collect::<Result<Vec<_>>>()?;

    Ok(QueryResult::Rows { columns, rows })
  }

  pub fn close(&mut self) -> Result<()> {
    if self.pool.in_transaction() {
      self.pool.rollback()?;
    }
    self.pool.close()?;
    
    Ok(())
  }
}

struct Source { name: String, columns: Vec<String>, rows: Vec<Vec<Value>> }

fn load_source(pool: &mut BufferPool, tref: &TableRef) -> Result<Source> {
  let table = Table::open(pool, &tref.name)?;
  let columns = table.schema().columns().iter().map(|c| c.name.clone()).collect();
  let rows = table.scan(pool)?;
  
  Ok(Source { name: tref.alias.clone().unwrap_or_else(|| tref.name.clone()), columns, rows })
}

fn scope_of(sources: &[Source]) -> Result<Scope> {
  Ok(Scope::new(sources.iter().map(|s| ScopeTable::new(s.name.clone(), s.columns.clone())).collect())?)
}

enum Proj { Slice { start: usize, len: usize }, Expr(BoundExpr) }

fn bind_projection(items: &[SelectItem], sources: &[Source], scope: &Scope) -> Result<(Vec<String>, Vec<Proj>)> {
  let mut names = Vec::new();
  let mut projs = Vec::new();
  for item in items {
    match item {
      SelectItem::Wildcard => {
        names.extend(sources.iter().flat_map(|s| s.columns.iter().cloned()));
        projs.push(Proj::Slice { start: 0, len: scope.len() });
      }
      SelectItem::QualifiedWildcard(q) => {
        let mut start = 0;
        let src = sources.iter().find(|s| {
          if s.name.eq_ignore_ascii_case(q) { return true; }
          start += s.columns.len();
          false
        }).ok_or_else(|| EvalError::UnknownTable { table: q.clone() })?;
        names.extend(src.columns.iter().cloned());
        projs.push(Proj::Slice { start, len: src.columns.len() });
      }
      SelectItem::Expr { expr, alias } => {
        names.push(alias.clone().unwrap_or_else(|| infer_expr_name(expr)));
        projs.push(Proj::Expr(bind_expr(expr, scope)?));
      }
    }
  }
  
  Ok((names, projs))
}

fn project_row(projs: &[Proj], row: &[Value]) -> Result<Vec<Value>> {
  let mut out = Vec::new();
  for p in projs {
    match p {
      Proj::Slice { start, len } => out.extend_from_slice(&row[*start..*start + *len]),
      Proj::Expr(e) => out.push(eval_bound(e, row)?),
    }
  }
  
  Ok(out)
}

fn nested_loop_join(left: Vec<Vec<Value>>, right: &[Vec<Value>], on: &BoundExpr) -> Result<Vec<Vec<Value>>> {
  let mut out = Vec::new();
  for l in &left {
    for r in right {
      let mut combined = Vec::with_capacity(l.len() + r.len());
      combined.extend_from_slice(l);
      combined.extend_from_slice(r);
      if eval_predicate(on, &combined)? {
        out.push(combined);
      }
    }
  }
  
  Ok(out)
}

fn sort_rows(rows: Vec<Vec<Value>>, specs: &[(BoundExpr, bool)]) -> Result<Vec<Vec<Value>>> {
  let mut keyed = Vec::with_capacity(rows.len());
  for row in rows {
    let keys = specs.iter().map(|(e, _)| eval_bound(e, &row)).collect::<std::result::Result<Vec<_>, _>>()?;
    keyed.push((keys, row));
  }

  for k in 0..specs.len() {
    let mut seen: Option<DataType> = None;
    for (keys, _) in &keyed {
      let Some(t) = keys[k].data_type() else { continue };
      let numeric = |d: DataType| matches!(d, DataType::Int | DataType::Float);
      match seen {
        None => seen = Some(t),
        Some(p) if p != t && !(numeric(p) && numeric(t)) => {
          return Err(EvalError::ComparisonTypeMismatch { left: p, right: t }.into());
        }
        _ => {}
      }
    }
  }

  keyed.sort_by(|(a, _), (b, _)| {
    for ((x, y), (_, desc)) in a.iter().zip(b).zip(specs) {
      let ord = cmp_values(x, y);
      if ord != Ordering::Equal {
        return if *desc { ord.reverse() } else { ord };
      }
    }
    Ordering::Equal
  });
  
  Ok(keyed.into_iter().map(|(_, row)| row).collect())
}

fn cmp_values(a: &Value, b: &Value) -> Ordering {
  match (a, b) {
    (Value::Null, Value::Null) => Ordering::Equal,
    (Value::Null, _) => Ordering::Less,
    (_, Value::Null) => Ordering::Greater,
    (Value::Int(x), Value::Int(y)) => x.cmp(y),
    (Value::Float(x), Value::Float(y)) => x.total_cmp(y),
    (Value::Int(x), Value::Float(y)) => (*x as f64).total_cmp(y),
    (Value::Float(x), Value::Int(y)) => x.total_cmp(&(*y as f64)),
    (Value::Text(x), Value::Text(y)) => x.cmp(y),
    (Value::Bool(x), Value::Bool(y)) => x.cmp(y),
    _ => Ordering::Equal,
  }
}

fn infer_expr_name(expr: &Expr) -> String {
  match expr {
    Expr::ColumnRef { column, .. } => column.clone(),
    _ => "?column?".to_string(),
  }
}
