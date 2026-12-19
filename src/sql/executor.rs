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

#[cfg(test)]
mod tests {
  use crate::storage::paging::pager::Pager;

use super::*;
  use std::path::{Path, PathBuf};
  use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};
 
  fn open_engine(path: &Path) -> Engine {
    let pager = Pager::open(path).expect("failed to open pager");
    let pool = BufferPool::new(pager, 64);
    Engine::new(pool)
  }
 
  static COUNTER: AtomicUsize = AtomicUsize::new(0);
 
  struct TempDir(PathBuf);
 
  impl TempDir {
    fn new() -> Self {
      let id = COUNTER.fetch_add(1, AtomicOrdering::SeqCst);
      let p = std::env::temp_dir().join(format!("tinydb-exec-test-{}-{}", std::process::id(), id));
      std::fs::create_dir_all(&p).unwrap();
      TempDir(p)
    }
  }
 
  impl Drop for TempDir {
    fn drop(&mut self) {
      let _ = std::fs::remove_dir_all(&self.0);
    }
  }
 
  struct Db {
    _dir: TempDir,
    path: PathBuf,
    eng: Engine,
  }
 
  impl Db {
    fn new() -> Self {
      let dir = TempDir::new();
      let path = dir.0.join("test.db");
      let eng = open_engine(&path);
      Db { _dir: dir, path, eng }
    }
 
    /// Cleanly close and reopen the same database file.
    fn reopen(&mut self) {
      self.eng.close().expect("close failed");
      self.eng = open_engine(&self.path);
    }
 
    /// Run a script, panicking on error.
    fn run(&mut self, sql: &str) {
      self.eng
        .execute_sql(sql)
        .unwrap_or_else(|e| panic!("{sql:?} failed: {e}"));
    }
 
    /// Run a script, return the last result.
    fn q(&mut self, sql: &str) -> QueryResult {
      self.eng
        .execute_sql(sql)
        .unwrap_or_else(|e| panic!("{sql:?} failed: {e}"))
        .pop()
        .expect("no result")
    }
 
    fn rows(&mut self, sql: &str) -> Vec<Vec<Value>> {
      match self.q(sql) {
        QueryResult::Rows { rows, .. } => rows,
        other => panic!("expected rows, got {other:?}"),
      }
    }
 
    fn columns(&mut self, sql: &str) -> Vec<String> {
      match self.q(sql) {
        QueryResult::Rows { columns, .. } => columns,
        other => panic!("expected rows, got {other:?}"),
      }
    }
 
    fn err(&mut self, sql: &str) -> ExecError {
      match self.eng.execute_sql(sql) {
        Ok(r) => panic!("expected error for {sql:?}, got {r:?}"),
        Err(e) => e,
      }
    }
 
    fn count(&mut self, table: &str) -> usize {
      self.rows(&format!("SELECT * FROM {table}")).len()
    }
 
    fn affected(&mut self, sql: &str) -> u64 {
      match self.q(sql) {
        QueryResult::Affected(n) => n,
        other => panic!("expected Affected, got {other:?}"),
      }
    }
  }
 
  fn i(n: i64) -> Value {
    Value::Int(n)
  }
  fn t(s: &str) -> Value {
    Value::Text(s.to_string())
  }
  fn f(x: f64) -> Value {
    Value::Float(x)
  }
  fn n() -> Value {
    Value::Null
  }
  fn names(v: &[&str]) -> Vec<String> {
    v.iter().map(|s| s.to_string()).collect()
  }
 
  fn is_table_or_catalog_err(e: &ExecError) -> bool {
    matches!(e, ExecError::Table(_) | ExecError::Catalog(_))
  }
 
  fn people(db: &mut Db) {
    db.run(
      "CREATE TABLE people (id INT PRIMARY KEY, name TEXT, age INT, score FLOAT);
       INSERT INTO people VALUES
         (1, 'alice', 30, 1.5),
         (2, 'bob',   25, 2.5),
         (3, 'carol', 30, NULL),
         (4, 'dave',  NULL, 3.5),
         (5, 'erin',  25, 0.5);",
    );
  }
 
  fn join_fixture(db: &mut Db) {
    db.run(
      "CREATE TABLE users (id INT PRIMARY KEY, name TEXT);
       CREATE TABLE orders (oid INT PRIMARY KEY, user_id INT, amount INT);
       CREATE TABLE notes (nid INT PRIMARY KEY, oid INT, note TEXT);
       INSERT INTO users VALUES (1, 'ann'), (2, 'ben'), (3, 'cat');
       INSERT INTO orders VALUES (10, 1, 100), (11, 1, 50), (12, 2, 75), (13, NULL, 5), (14, 9, 1);
       INSERT INTO notes VALUES (1, 10, 'gift'), (2, 12, 'rush');",
    );
  }
 
  #[test]
  fn create_insert_select_roundtrip() {
    let mut db = Db::new();
    assert_eq!(
      db.q("CREATE TABLE t (id INT PRIMARY KEY, name TEXT)"),
      QueryResult::Ok
    );
    assert_eq!(db.q("INSERT INTO t VALUES (1, 'a'), (2, 'b')"), QueryResult::Affected(2));
    assert_eq!(
      db.q("SELECT * FROM t"),
      QueryResult::Rows {
        columns: names(&["id", "name"]),
        rows: vec![vec![i(1), t("a")], vec![i(2), t("b")]],
      }
    );
  }
 
  #[test]
  fn select_from_empty_table_returns_columns_and_no_rows() {
    let mut db = Db::new();
    db.run("CREATE TABLE t (id INT PRIMARY KEY, name TEXT)");
    assert_eq!(
      db.q("SELECT * FROM t"),
      QueryResult::Rows { columns: names(&["id", "name"]), rows: vec![] }
    );
  }
 
  #[test]
  fn rows_come_back_in_primary_key_order() {
    let mut db = Db::new();
    db.run("CREATE TABLE t (id INT PRIMARY KEY)");
    db.run("INSERT INTO t VALUES (3), (-5), (1), (2)");
    assert_eq!(
      db.rows("SELECT id FROM t"),
      vec![vec![i(-5)], vec![i(1)], vec![i(2)], vec![i(3)]]
    );
  }
 
  #[test]
  fn data_survives_reopen() {
    let mut db = Db::new();
    db.run("CREATE TABLE t (id INT PRIMARY KEY, name TEXT)");
    db.run("INSERT INTO t VALUES (1, 'a'), (2, 'b')");
    db.reopen();
    assert_eq!(
      db.rows("SELECT * FROM t"),
      vec![vec![i(1), t("a")], vec![i(2), t("b")]]
    );
  }
 
  #[test]
  fn updates_deletes_and_drops_survive_reopen() {
    let mut db = Db::new();
    db.run("CREATE TABLE keep (id INT PRIMARY KEY, v INT)");
    db.run("CREATE TABLE gone (id INT PRIMARY KEY)");
    db.run("INSERT INTO keep VALUES (1, 10), (2, 20), (3, 30)");
    db.run("UPDATE keep SET v = 99 WHERE id = 1");
    db.run("DELETE FROM keep WHERE id = 2");
    db.run("DROP TABLE gone");
    db.reopen();
 
    assert_eq!(db.rows("SELECT * FROM keep"), vec![vec![i(1), i(99)], vec![i(3), i(30)]]);
    assert!(is_table_or_catalog_err(&db.err("SELECT * FROM gone")));
  }
 
  #[test]
  fn multiple_reopen_cycles() {
    let mut db = Db::new();
    db.run("CREATE TABLE t (id INT PRIMARY KEY)");
    for round in 0..4 {
      db.run(&format!("INSERT INTO t VALUES ({round})"));
      db.reopen();
      assert_eq!(db.count("t"), round as usize + 1);
    }
  }
 
  #[test]
  fn large_insert_spanning_many_pages_survives_reopen() {
    let mut db = Db::new();
    db.run("CREATE TABLE t (id INT PRIMARY KEY, pad TEXT)");
    let pad = "x".repeat(100);
    let values: Vec<String> = (0..500).rev().map(|k| format!("({k}, '{pad}')")).collect();
    db.run(&format!("INSERT INTO t VALUES {}", values.join(", ")));
    db.reopen();
 
    let rows = db.rows("SELECT id FROM t");
    assert_eq!(rows.len(), 500);
    for (idx, row) in rows.iter().enumerate() {
      assert_eq!(row[0], i(idx as i64), "rows must be in key order");
    }
  }
 
  #[test]
  fn committed_autocommit_data_survives_crash_without_close() {
    let dir = TempDir::new();
    let path = dir.0.join("test.db");
    {
      let mut eng = open_engine(&path);
      eng.execute_sql("CREATE TABLE t (id INT PRIMARY KEY)").unwrap();
      eng.execute_sql("INSERT INTO t VALUES (1), (2)").unwrap();
    }
    let mut eng = open_engine(&path);
    let r = eng.execute_sql("SELECT * FROM t").unwrap().pop().unwrap();
    assert_eq!(
      r,
      QueryResult::Rows { columns: names(&["id"]), rows: vec![vec![i(1)], vec![i(2)]] }
    );
  }
 
  #[test]
  fn uncommitted_transaction_is_lost_on_crash() {
    let dir = TempDir::new();
    let path = dir.0.join("test.db");
    {
      let mut eng = open_engine(&path);
      eng.execute_sql("CREATE TABLE t (id INT PRIMARY KEY)").unwrap();
      eng.execute_sql("BEGIN").unwrap();
      eng.execute_sql("INSERT INTO t VALUES (1)").unwrap();
    }
    let mut eng = open_engine(&path);
    let r = eng.execute_sql("SELECT * FROM t").unwrap().pop().unwrap();
    assert_eq!(r, QueryResult::Rows { columns: names(&["id"]), rows: vec![] });
  }
 
  #[test]
  fn execute_sql_returns_one_result_per_statement() {
    let mut db = Db::new();
    let r = db
      .eng
      .execute_sql("CREATE TABLE t (id INT PRIMARY KEY); INSERT INTO t VALUES (1); SELECT * FROM t;")
      .unwrap();
    assert_eq!(r.len(), 3);
    assert_eq!(r[0], QueryResult::Ok);
    assert_eq!(r[1], QueryResult::Affected(1));
    assert!(matches!(r[2], QueryResult::Rows { .. }));
  }
 
  #[test]
  fn empty_script_returns_no_results() {
    let mut db = Db::new();
    assert!(db.eng.execute_sql("").unwrap().is_empty());
  }
 
  #[test]
  fn parse_error_runs_nothing() {
    let mut db = Db::new();
    db.run("CREATE TABLE t (id INT PRIMARY KEY)");
    let e = db.err("INSERT INTO t VALUES (1); SELEKT 1");
    assert!(matches!(e, ExecError::Parse(_)));
    assert_eq!(db.count("t"), 0, "the whole script is parsed before anything executes");
  }
 
  #[test]
  fn script_stops_at_first_runtime_error_and_keeps_earlier_autocommits() {
    let mut db = Db::new();
    db.run("CREATE TABLE t (id INT PRIMARY KEY)");
    let e = db.err("INSERT INTO t VALUES (1); INSERT INTO t VALUES (1); INSERT INTO t VALUES (2)");
    assert!(matches!(e, ExecError::Table(_)));
    assert_eq!(db.rows("SELECT id FROM t"), vec![vec![i(1)]]);
  }
 
  #[test]
  fn multi_row_insert_with_duplicate_key_in_the_statement_leaves_nothing() {
    let mut db = Db::new();
    db.run("CREATE TABLE t (id INT PRIMARY KEY)");
    let e = db.err("INSERT INTO t VALUES (1), (2), (1)");
    assert!(matches!(e, ExecError::Table(_)));
    assert_eq!(db.count("t"), 0);
  }
 
  #[test]
  fn multi_row_insert_colliding_with_existing_row_leaves_only_existing() {
    let mut db = Db::new();
    db.run("CREATE TABLE t (id INT PRIMARY KEY)");
    db.run("INSERT INTO t VALUES (5)");
    let e = db.err("INSERT INTO t VALUES (6), (7), (5)");
    assert!(matches!(e, ExecError::Table(_)));
    assert_eq!(db.rows("SELECT id FROM t"), vec![vec![i(5)]]);
  }
 
  #[test]
  fn failed_insert_does_not_poison_following_statements() {
    let mut db = Db::new();
    db.run("CREATE TABLE t (id INT PRIMARY KEY)");
    let _ = db.err("INSERT INTO t VALUES (1), (1)");
    db.run("INSERT INTO t VALUES (1)");
    assert_eq!(db.count("t"), 1);
  }
 
  #[test]
  fn failed_insert_stays_rolled_back_after_reopen() {
    let mut db = Db::new();
    db.run("CREATE TABLE t (id INT PRIMARY KEY)");
    let _ = db.err("INSERT INTO t VALUES (1), (2), (1)");
    db.reopen();
    assert_eq!(db.count("t"), 0);
  }
 
  #[test]
  fn evaluation_error_in_a_later_row_prevents_all_inserts() {
    let mut db = Db::new();
    db.run("CREATE TABLE t (id INT PRIMARY KEY)");
    let e = db.err("INSERT INTO t VALUES (1), (2 / 0)");
    assert!(matches!(e, ExecError::Eval(EvalError::DivisionByZero)));
    assert_eq!(db.count("t"), 0);
  }
 
  #[test]
  fn failed_update_changes_no_rows() {
    let mut db = Db::new();
    db.run("CREATE TABLE t (id INT PRIMARY KEY, n INT)");
    db.run("INSERT INTO t VALUES (1, 5), (2, 0), (3, 10)");
    let e = db.err("UPDATE t SET n = 10 / n");
    assert!(matches!(e, ExecError::Eval(EvalError::DivisionByZero)));
    assert_eq!(
      db.rows("SELECT n FROM t"),
      vec![vec![i(5)], vec![i(0)], vec![i(10)]]
    );
  }
 
  #[test]
  fn begin_commit_makes_changes_durable() {
    let mut db = Db::new();
    db.run("CREATE TABLE t (id INT PRIMARY KEY)");
    assert_eq!(db.q("BEGIN"), QueryResult::Ok);
    db.run("INSERT INTO t VALUES (1)");
    assert_eq!(db.q("COMMIT"), QueryResult::Ok);
    db.reopen();
    assert_eq!(db.count("t"), 1);
  }
 
  #[test]
  fn begin_rollback_discards_changes() {
    let mut db = Db::new();
    db.run("CREATE TABLE t (id INT PRIMARY KEY)");
    db.run("INSERT INTO t VALUES (1)");
    db.run("BEGIN");
    db.run("INSERT INTO t VALUES (2)");
    db.run("UPDATE t SET id = id WHERE id = 1");
    db.run("DELETE FROM t WHERE id = 1");
    assert_eq!(db.q("ROLLBACK"), QueryResult::Ok);
    assert_eq!(db.rows("SELECT id FROM t"), vec![vec![i(1)]]);
    db.reopen();
    assert_eq!(db.rows("SELECT id FROM t"), vec![vec![i(1)]]);
  }
 
  #[test]
  fn transaction_sees_its_own_uncommitted_changes() {
    let mut db = Db::new();
    db.run("CREATE TABLE t (id INT PRIMARY KEY, v INT)");
    db.run("BEGIN");
    db.run("INSERT INTO t VALUES (1, 1)");
    db.run("UPDATE t SET v = 2");
    assert_eq!(db.rows("SELECT * FROM t"), vec![vec![i(1), i(2)]]);
    db.run("COMMIT");
  }
 
  #[test]
  fn multiple_statements_in_one_script_transaction() {
    let mut db = Db::new();
    db.run("CREATE TABLE t (id INT PRIMARY KEY)");
    db.run("BEGIN; INSERT INTO t VALUES (1); INSERT INTO t VALUES (2); COMMIT;");
    assert_eq!(db.count("t"), 2);
    db.run("BEGIN; INSERT INTO t VALUES (3); ROLLBACK;");
    assert_eq!(db.count("t"), 2);
  }
 
  #[test]
  fn create_table_then_rollback_leaves_no_table() {
    let mut db = Db::new();
    db.run("BEGIN");
    db.run("CREATE TABLE t (id INT PRIMARY KEY)");
    db.run("INSERT INTO t VALUES (1)");
    db.run("ROLLBACK");
 
    assert!(is_table_or_catalog_err(&db.err("SELECT * FROM t")));
    db.run("CREATE TABLE t (id INT PRIMARY KEY, extra TEXT)");
    assert_eq!(db.columns("SELECT * FROM t"), names(&["id", "extra"]));
    assert_eq!(db.count("t"), 0);
  }
 
  #[test]
  fn create_table_then_rollback_stays_gone_after_reopen() {
    let mut db = Db::new();
    db.run("BEGIN");
    db.run("CREATE TABLE t (id INT PRIMARY KEY)");
    db.run("ROLLBACK");
    db.reopen();
    assert!(is_table_or_catalog_err(&db.err("SELECT * FROM t")));
  }
 
  #[test]
  fn drop_table_then_rollback_restores_table_and_data() {
    let mut db = Db::new();
    db.run("CREATE TABLE t (id INT PRIMARY KEY)");
    db.run("INSERT INTO t VALUES (1), (2)");
    db.run("BEGIN");
    db.run("DROP TABLE t");
    db.run("ROLLBACK");
    assert_eq!(db.rows("SELECT id FROM t"), vec![vec![i(1)], vec![i(2)]]);
    db.reopen();
    assert_eq!(db.count("t"), 2);
  }
 
  #[test]
  fn drop_table_inside_committed_transaction_persists() {
    let mut db = Db::new();
    db.run("CREATE TABLE t (id INT PRIMARY KEY)");
    db.run("BEGIN; DROP TABLE t; COMMIT;");
    db.reopen();
    assert!(is_table_or_catalog_err(&db.err("SELECT * FROM t")));
  }
 
  #[test]
  fn error_inside_begin_rolls_back_everything() {
    let mut db = Db::new();
    db.run("CREATE TABLE t (id INT PRIMARY KEY)");
    db.run("INSERT INTO t VALUES (100)");
 
    db.run("BEGIN");
    db.run("INSERT INTO t VALUES (1)");
    db.run("INSERT INTO t VALUES (2)");
    let e = db.err("INSERT INTO t VALUES (1)");
    assert!(matches!(e, ExecError::Table(_)));
 
    assert_eq!(db.rows("SELECT id FROM t"), vec![vec![i(100)]]);
  }
 
  #[test]
  fn after_an_error_the_transaction_is_over() {
    let mut db = Db::new();
    db.run("CREATE TABLE t (id INT PRIMARY KEY)");
    db.run("BEGIN");
    let _ = db.err("INSERT INTO t VALUES (1), (1)");
 
    assert!(matches!(db.err("COMMIT"), ExecError::NoActiveTransaction));
    assert!(matches!(db.err("ROLLBACK"), ExecError::NoActiveTransaction));
    db.run("BEGIN");
    db.run("ROLLBACK");
  }
 
  #[test]
  fn statements_after_a_rolled_back_error_autocommit_again() {
    let mut db = Db::new();
    db.run("CREATE TABLE t (id INT PRIMARY KEY)");
    db.run("BEGIN");
    let _ = db.err("SELECT * FROM missing");
    db.run("INSERT INTO t VALUES (1)");
    db.reopen();
    assert_eq!(db.count("t"), 1);
  }
 
  #[test]
  fn error_in_a_scripted_transaction_aborts_the_rest() {
    let mut db = Db::new();
    db.run("CREATE TABLE t (id INT PRIMARY KEY)");
    let e = db.err("BEGIN; INSERT INTO t VALUES (1); INSERT INTO t VALUES (1); INSERT INTO t VALUES (2); COMMIT;");
    assert!(matches!(e, ExecError::Table(_)));
    assert_eq!(db.count("t"), 0);
  }
 
  #[test]
  fn begin_twice_is_an_error_and_keeps_the_first_transaction() {
    let mut db = Db::new();
    db.run("CREATE TABLE t (id INT PRIMARY KEY)");
    db.run("BEGIN");
    db.run("INSERT INTO t VALUES (1)");
    assert!(matches!(db.err("BEGIN"), ExecError::AlreadyInTransaction));
 
    assert_eq!(db.count("t"), 1);
    db.run("ROLLBACK");
    assert_eq!(db.count("t"), 0);
  }
 
  #[test]
  fn commit_without_transaction_is_an_error() {
    let mut db = Db::new();
    assert!(matches!(db.err("COMMIT"), ExecError::NoActiveTransaction));
  }
 
  #[test]
  fn rollback_without_transaction_is_an_error() {
    let mut db = Db::new();
    assert!(matches!(db.err("ROLLBACK"), ExecError::NoActiveTransaction));
  }
 
  #[test]
  fn commit_twice_is_an_error() {
    let mut db = Db::new();
    db.run("BEGIN");
    db.run("COMMIT");
    assert!(matches!(db.err("COMMIT"), ExecError::NoActiveTransaction));
  }
 
  #[test]
  fn empty_transaction_commits_and_rolls_back_cleanly() {
    let mut db = Db::new();
    db.run("BEGIN; COMMIT;");
    db.run("BEGIN; ROLLBACK;");
  }
 
  #[test]
  fn close_rolls_back_an_open_transaction() {
    let mut db = Db::new();
    db.run("CREATE TABLE t (id INT PRIMARY KEY)");
    db.run("BEGIN");
    db.run("INSERT INTO t VALUES (1)");
    db.reopen();
    assert_eq!(db.count("t"), 0);
  }
 
  #[test]
  fn close_without_a_transaction_succeeds() {
    let mut db = Db::new();
    db.eng.close().unwrap();
  }
 
  #[test]
  fn create_table_twice_fails() {
    let mut db = Db::new();
    db.run("CREATE TABLE t (id INT PRIMARY KEY)");
    assert!(matches!(
      db.err("CREATE TABLE t (id INT PRIMARY KEY)"),
      ExecError::Catalog(CatalogError::TableExists { .. })
    ));
  }
 
  #[test]
  fn create_table_if_not_exists_is_a_noop_when_present() {
    let mut db = Db::new();
    db.run("CREATE TABLE t (id INT PRIMARY KEY, a TEXT)");
    db.run("INSERT INTO t VALUES (1, 'x')");
    assert_eq!(db.q("CREATE TABLE IF NOT EXISTS t (id INT PRIMARY KEY, b INT)"), QueryResult::Ok);
    assert_eq!(db.columns("SELECT * FROM t"), names(&["id", "a"]));
    assert_eq!(db.rows("SELECT * FROM t"), vec![vec![i(1), t("x")]]);
  }
 
  #[test]
  fn create_table_if_not_exists_creates_when_absent() {
    let mut db = Db::new();
    assert_eq!(db.q("CREATE TABLE IF NOT EXISTS t (id INT PRIMARY KEY)"), QueryResult::Ok);
    assert_eq!(db.count("t"), 0);
  }
 
  #[test]
  fn drop_table_removes_it() {
    let mut db = Db::new();
    db.run("CREATE TABLE t (id INT PRIMARY KEY)");
    db.run("INSERT INTO t VALUES (1)");
    assert_eq!(db.q("DROP TABLE t"), QueryResult::Ok);
    assert!(is_table_or_catalog_err(&db.err("SELECT * FROM t")));
  }
 
  #[test]
  fn drop_missing_table_fails() {
    let mut db = Db::new();
    assert!(matches!(
      db.err("DROP TABLE nope"),
      ExecError::Catalog(CatalogError::TableNotFound { .. })
    ));
  }
 
  #[test]
  fn drop_table_if_exists_is_a_noop_when_missing() {
    let mut db = Db::new();
    assert_eq!(db.q("DROP TABLE IF EXISTS nope"), QueryResult::Ok);
    db.run("CREATE TABLE t (id INT PRIMARY KEY)");
    assert_eq!(db.q("DROP TABLE IF EXISTS t"), QueryResult::Ok);
    assert!(is_table_or_catalog_err(&db.err("SELECT * FROM t")));
  }
 
  #[test]
  fn dropped_table_name_can_be_reused_with_fresh_data() {
    let mut db = Db::new();
    db.run("CREATE TABLE t (id INT PRIMARY KEY)");
    db.run("INSERT INTO t VALUES (1), (2)");
    db.run("DROP TABLE t");
    db.run("CREATE TABLE t (id INT PRIMARY KEY, x TEXT)");
    assert_eq!(db.count("t"), 0);
    assert_eq!(db.columns("SELECT * FROM t"), names(&["id", "x"]));
  }
 
  #[test]
  fn statements_on_missing_tables_fail() {
    let mut db = Db::new();
    assert!(is_table_or_catalog_err(&db.err("SELECT * FROM nope")));
    assert!(is_table_or_catalog_err(&db.err("INSERT INTO nope VALUES (1)")));
    assert!(is_table_or_catalog_err(&db.err("UPDATE nope SET a = 1")));
    assert!(is_table_or_catalog_err(&db.err("DELETE FROM nope")));
  }
 
  fn abc(db: &mut Db) {
    db.run("CREATE TABLE t (id INT PRIMARY KEY, a TEXT, b INT)");
  }
 
  #[test]
  fn insert_with_column_list_in_any_order() {
    let mut db = Db::new();
    abc(&mut db);
    db.run("INSERT INTO t (b, id, a) VALUES (7, 1, 'x')");
    assert_eq!(db.rows("SELECT * FROM t"), vec![vec![i(1), t("x"), i(7)]]);
  }
 
  #[test]
  fn insert_missing_columns_default_to_null() {
    let mut db = Db::new();
    abc(&mut db);
    db.run("INSERT INTO t (id) VALUES (1)");
    db.run("INSERT INTO t (id, b) VALUES (2, 5)");
    assert_eq!(
      db.rows("SELECT * FROM t"),
      vec![vec![i(1), n(), n()], vec![i(2), n(), i(5)]]
    );
  }
 
  #[test]
  fn insert_omitting_the_primary_key_is_rejected() {
    let mut db = Db::new();
    abc(&mut db);
    assert!(db.eng.execute_sql("INSERT INTO t (a) VALUES ('x')").is_err());
    assert_eq!(db.count("t"), 0);
  }
 
  #[test]
  fn insert_explicit_null_primary_key_is_rejected() {
    let mut db = Db::new();
    abc(&mut db);
    assert!(db.eng.execute_sql("INSERT INTO t VALUES (NULL, 'x', 1)").is_err());
    assert_eq!(db.count("t"), 0);
  }
 
  #[test]
  fn insert_duplicate_column_in_list() {
    let mut db = Db::new();
    abc(&mut db);
    match db.err("INSERT INTO t (id, a, id) VALUES (1, 'x', 2)") {
      ExecError::DuplicateColumn(c) => assert_eq!(c, "id"),
      other => panic!("unexpected {other:?}"),
    }
    assert_eq!(db.count("t"), 0);
  }
 
  #[test]
  fn insert_unknown_column_in_list() {
    let mut db = Db::new();
    abc(&mut db);
    match db.err("INSERT INTO t (id, zzz) VALUES (1, 2)") {
      ExecError::Eval(EvalError::UnknownColumn { table, column }) => {
        assert_eq!(table.as_deref(), Some("t"));
        assert_eq!(column, "zzz");
      }
      other => panic!("unexpected {other:?}"),
    }
  }
 
  #[test]
  fn insert_value_count_mismatch_with_column_list() {
    let mut db = Db::new();
    abc(&mut db);
    assert!(matches!(
      db.err("INSERT INTO t (id, a) VALUES (1)"),
      ExecError::ColumnCountMismatch { expected: 2, got: 1 }
    ));
    assert!(matches!(
      db.err("INSERT INTO t (id) VALUES (1, 'x')"),
      ExecError::ColumnCountMismatch { expected: 1, got: 2 }
    ));
  }
 
  #[test]
  fn insert_value_count_mismatch_without_column_list() {
    let mut db = Db::new();
    abc(&mut db);
    assert!(matches!(
      db.err("INSERT INTO t VALUES (1)"),
      ExecError::ColumnCountMismatch { expected: 3, got: 1 }
    ));
    assert!(matches!(
      db.err("INSERT INTO t VALUES (1, 'a', 2, 3)"),
      ExecError::ColumnCountMismatch { expected: 3, got: 4 }
    ));
  }
 
  #[test]
  fn count_mismatch_in_a_later_row_inserts_nothing() {
    let mut db = Db::new();
    abc(&mut db);
    assert!(matches!(
      db.err("INSERT INTO t VALUES (1, 'a', 1), (2, 'b')"),
      ExecError::ColumnCountMismatch { .. }
    ));
    assert_eq!(db.count("t"), 0);
  }
 
  #[test]
  fn insert_coerces_int_to_float() {
    let mut db = Db::new();
    db.run("CREATE TABLE m (id INT PRIMARY KEY, x FLOAT)");
    db.run("INSERT INTO m VALUES (1, 5), (2, -3), (3, 2.5)");
    assert_eq!(
      db.rows("SELECT x FROM m"),
      vec![vec![f(5.0)], vec![f(-3.0)], vec![f(2.5)]]
    );
  }
 
  #[test]
  fn insert_does_not_coerce_float_to_int_or_other_types() {
    let mut db = Db::new();
    db.run("CREATE TABLE m (id INT PRIMARY KEY, s TEXT, b BOOL, x FLOAT)");
    assert!(matches!(
      db.err("INSERT INTO m (id) VALUES (1.5)"),
      ExecError::Eval(EvalError::TypeMismatch { expected: "INTEGER", .. })
    ));
    assert!(matches!(
      db.err("INSERT INTO m (id, s) VALUES (1, 5)"),
      ExecError::Eval(EvalError::TypeMismatch { expected: "TEXT", .. })
    ));
    assert!(matches!(
      db.err("INSERT INTO m (id, b) VALUES (1, 1)"),
      ExecError::Eval(EvalError::TypeMismatch { expected: "BOOLEAN", .. })
    ));
    assert!(matches!(
      db.err("INSERT INTO m (id, x) VALUES (1, 'x')"),
      ExecError::Eval(EvalError::TypeMismatch { expected: "FLOAT", .. })
    ));
    assert_eq!(db.count("m"), 0);
  }
 
  #[test]
  fn insert_evaluates_constant_expressions() {
    let mut db = Db::new();
    db.run("CREATE TABLE m (id INT PRIMARY KEY, x FLOAT, s TEXT)");
    db.run("INSERT INTO m VALUES (1 + 2, 1 + 1, 'a')");
    assert_eq!(db.rows("SELECT * FROM m"), vec![vec![i(3), f(2.0), t("a")]]);
  }
 
  #[test]
  fn insert_rejects_column_references_in_values() {
    let mut db = Db::new();
    abc(&mut db);
    assert!(matches!(
      db.err("INSERT INTO t VALUES (1, 'a', id)"),
      ExecError::Eval(EvalError::UnknownColumn { .. })
    ));
  }
 
  #[test]
  fn insert_null_into_every_type() {
    let mut db = Db::new();
    db.run("CREATE TABLE m (id INT PRIMARY KEY, i INT, s TEXT, f FLOAT, b BOOL)");
    db.run("INSERT INTO m VALUES (1, NULL, NULL, NULL, NULL)");
    assert_eq!(db.rows("SELECT * FROM m"), vec![vec![i(1), n(), n(), n(), n()]]);
  }
 
  #[test]
  fn insert_all_types_roundtrip() {
    let mut db = Db::new();
    db.run("CREATE TABLE m (id INT PRIMARY KEY, s TEXT, f FLOAT, b BOOL)");
    db.run("INSERT INTO m VALUES (-1, 'héllo 🦀', -0.5, TRUE), (2, '', 0.0, FALSE)");
    db.reopen();
    assert_eq!(
      db.rows("SELECT * FROM m"),
      vec![
        vec![i(-1), t("héllo 🦀"), f(-0.5), Value::Bool(true)],
        vec![i(2), t(""), f(0.0), Value::Bool(false)],
      ]
    );
  }
 
  #[test]
  fn insert_reports_affected_row_count() {
    let mut db = Db::new();
    abc(&mut db);
    assert_eq!(db.affected("INSERT INTO t VALUES (1, 'a', 1)"), 1);
    assert_eq!(db.affected("INSERT INTO t VALUES (2, 'a', 1), (3, 'a', 1), (4, 'a', 1)"), 3);
  }
 
  fn nums(db: &mut Db) {
    db.run(
      "CREATE TABLE t (id INT PRIMARY KEY, a INT, b INT, x FLOAT);
       INSERT INTO t VALUES (1, 10, 100, 1.0), (2, 20, 200, 2.0), (3, 30, 300, 3.0);",
    );
  }
 
  #[test]
  fn update_without_where_touches_every_row() {
    let mut db = Db::new();
    nums(&mut db);
    assert_eq!(db.affected("UPDATE t SET a = 0"), 3);
    assert_eq!(
      db.rows("SELECT a FROM t"),
      vec![vec![i(0)], vec![i(0)], vec![i(0)]]
    );
  }
 
  #[test]
  fn update_with_where_touches_only_matching_rows() {
    let mut db = Db::new();
    nums(&mut db);
    assert_eq!(db.affected("UPDATE t SET a = 99 WHERE id >= 2"), 2);
    assert_eq!(
      db.rows("SELECT id, a FROM t"),
      vec![vec![i(1), i(10)], vec![i(2), i(99)], vec![i(3), i(99)]]
    );
  }
 
  #[test]
  fn update_matching_nothing_affects_zero() {
    let mut db = Db::new();
    nums(&mut db);
    assert_eq!(db.affected("UPDATE t SET a = 1 WHERE id = 42"), 0);
    assert_eq!(db.rows("SELECT a FROM t"), vec![vec![i(10)], vec![i(20)], vec![i(30)]]);
  }
 
  #[test]
  fn update_on_empty_table() {
    let mut db = Db::new();
    db.run("CREATE TABLE t (id INT PRIMARY KEY, a INT)");
    assert_eq!(db.affected("UPDATE t SET a = 1"), 0);
  }
 
  #[test]
  fn update_sees_old_values_so_a_swap_works() {
    let mut db = Db::new();
    nums(&mut db);
    db.run("UPDATE t SET a = b, b = a WHERE id = 1");
    assert_eq!(db.rows("SELECT a, b FROM t WHERE id = 1"), vec![vec![i(100), i(10)]]);
  }
 
  #[test]
  fn update_assignments_do_not_see_each_others_results() {
    let mut db = Db::new();
    nums(&mut db);
    db.run("UPDATE t SET a = a + 1, b = a + 1 WHERE id = 1");
    assert_eq!(db.rows("SELECT a, b FROM t WHERE id = 1"), vec![vec![i(11), i(11)]]);
  }
 
  #[test]
  fn update_self_referencing_expression() {
    let mut db = Db::new();
    nums(&mut db);
    db.run("UPDATE t SET a = a * 2 + 1");
    assert_eq!(db.rows("SELECT a FROM t"), vec![vec![i(21)], vec![i(41)], vec![i(61)]]);
  }
 
  #[test]
  fn update_primary_key_to_a_different_value_is_rejected() {
    let mut db = Db::new();
    nums(&mut db);
    assert!(matches!(
      db.err("UPDATE t SET id = id + 1"),
      ExecError::PrimaryKeyUpdateNotSupported
    ));
    assert!(matches!(
      db.err("UPDATE t SET id = 99 WHERE id = 1"),
      ExecError::PrimaryKeyUpdateNotSupported
    ));
    assert_eq!(
      db.rows("SELECT id FROM t"),
      vec![vec![i(1)], vec![i(2)], vec![i(3)]],
      "nothing may change when the update is rejected"
    );
  }
 
  #[test]
  fn update_primary_key_to_the_same_value_is_allowed() {
    let mut db = Db::new();
    nums(&mut db);
    assert_eq!(db.affected("UPDATE t SET id = id"), 3);
    assert_eq!(db.affected("UPDATE t SET id = 1, a = 5 WHERE id = 1"), 1);
    assert_eq!(db.rows("SELECT a FROM t WHERE id = 1"), vec![vec![i(5)]]);
  }
 
  #[test]
  fn rejected_pk_update_alongside_other_assignments_changes_nothing() {
    let mut db = Db::new();
    nums(&mut db);
    assert!(matches!(
      db.err("UPDATE t SET a = 0, id = id + 100"),
      ExecError::PrimaryKeyUpdateNotSupported
    ));
    assert_eq!(db.rows("SELECT a FROM t"), vec![vec![i(10)], vec![i(20)], vec![i(30)]]);
  }
 
  #[test]
  fn update_coerces_int_to_float() {
    let mut db = Db::new();
    nums(&mut db);
    db.run("UPDATE t SET x = 7 WHERE id = 1");
    assert_eq!(db.rows("SELECT x FROM t WHERE id = 1"), vec![vec![f(7.0)]]);
  }
 
  #[test]
  fn update_type_mismatch_is_rejected_atomically() {
    let mut db = Db::new();
    nums(&mut db);
    assert!(matches!(
      db.err("UPDATE t SET a = 'text'"),
      ExecError::Eval(EvalError::TypeMismatch { expected: "INTEGER", .. })
    ));
    assert!(matches!(
      db.err("UPDATE t SET a = 1.5"),
      ExecError::Eval(EvalError::TypeMismatch { expected: "INTEGER", .. })
    ));
    assert_eq!(db.rows("SELECT a FROM t"), vec![vec![i(10)], vec![i(20)], vec![i(30)]]);
  }
 
  #[test]
  fn update_to_null() {
    let mut db = Db::new();
    nums(&mut db);
    db.run("UPDATE t SET a = NULL WHERE id = 2");
    assert_eq!(db.rows("SELECT a FROM t WHERE id = 2"), vec![vec![n()]]);
  }
 
  #[test]
  fn update_unknown_column() {
    let mut db = Db::new();
    nums(&mut db);
    assert!(matches!(
      db.err("UPDATE t SET zzz = 1"),
      ExecError::Eval(EvalError::UnknownColumn { .. })
    ));
    assert!(matches!(
      db.err("UPDATE t SET a = zzz"),
      ExecError::Eval(EvalError::UnknownColumn { .. })
    ));
    assert!(matches!(
      db.err("UPDATE t SET a = 1 WHERE zzz = 1"),
      ExecError::Eval(EvalError::UnknownColumn { .. })
    ));
  }
 
  #[test]
  fn update_where_with_null_comparison_skips_row() {
    let mut db = Db::new();
    db.run("CREATE TABLE t (id INT PRIMARY KEY, a INT)");
    db.run("INSERT INTO t VALUES (1, NULL), (2, 5)");
    assert_eq!(db.affected("UPDATE t SET a = 0 WHERE a > 1"), 1);
    assert_eq!(db.rows("SELECT a FROM t"), vec![vec![n()], vec![i(0)]]);
  }
 
  #[test]
  fn update_where_must_be_boolean() {
    let mut db = Db::new();
    nums(&mut db);
    assert!(matches!(
      db.err("UPDATE t SET a = 0 WHERE a"),
      ExecError::Eval(EvalError::TypeMismatch { expected: "BOOLEAN", .. })
    ));
  }
 
  #[test]
  fn update_where_can_use_qualified_table_name() {
    let mut db = Db::new();
    nums(&mut db);
    assert_eq!(db.affected("UPDATE t SET a = 0 WHERE t.id = 1"), 1);
  }
 
  #[test]
  fn delete_without_where_removes_everything() {
    let mut db = Db::new();
    nums(&mut db);
    assert_eq!(db.affected("DELETE FROM t"), 3);
    assert_eq!(db.count("t"), 0);
  }
 
  #[test]
  fn delete_with_where_removes_only_matching_rows() {
    let mut db = Db::new();
    nums(&mut db);
    assert_eq!(db.affected("DELETE FROM t WHERE a > 10"), 2);
    assert_eq!(db.rows("SELECT id FROM t"), vec![vec![i(1)]]);
  }
 
  #[test]
  fn delete_matching_nothing_affects_zero() {
    let mut db = Db::new();
    nums(&mut db);
    assert_eq!(db.affected("DELETE FROM t WHERE id = 99"), 0);
    assert_eq!(db.count("t"), 3);
  }
 
  #[test]
  fn delete_from_empty_table() {
    let mut db = Db::new();
    db.run("CREATE TABLE t (id INT PRIMARY KEY)");
    assert_eq!(db.affected("DELETE FROM t"), 0);
  }
 
  #[test]
  fn delete_then_reinsert_same_key() {
    let mut db = Db::new();
    nums(&mut db);
    db.run("DELETE FROM t WHERE id = 2");
    db.run("INSERT INTO t VALUES (2, 0, 0, 0.0)");
    assert_eq!(db.rows("SELECT a FROM t WHERE id = 2"), vec![vec![i(0)]]);
  }
 
  #[test]
  fn delete_unknown_column_and_non_boolean_where() {
    let mut db = Db::new();
    nums(&mut db);
    assert!(matches!(
      db.err("DELETE FROM t WHERE zzz = 1"),
      ExecError::Eval(EvalError::UnknownColumn { .. })
    ));
    assert!(matches!(
      db.err("DELETE FROM t WHERE a"),
      ExecError::Eval(EvalError::TypeMismatch { expected: "BOOLEAN", .. })
    ));
    assert_eq!(db.count("t"), 3);
  }
 
  #[test]
  fn delete_with_null_predicate_keeps_row() {
    let mut db = Db::new();
    db.run("CREATE TABLE t (id INT PRIMARY KEY, a INT)");
    db.run("INSERT INTO t VALUES (1, NULL), (2, 5)");
    assert_eq!(db.affected("DELETE FROM t WHERE a < 5"), 0);
    assert_eq!(db.count("t"), 2);
  }
 
  #[test]
  fn delete_many_rows_across_pages() {
    let mut db = Db::new();
    db.run("CREATE TABLE t (id INT PRIMARY KEY, pad TEXT)");
    let pad = "y".repeat(100);
    let values: Vec<String> = (0..300).map(|k| format!("({k}, '{pad}')")).collect();
    db.run(&format!("INSERT INTO t VALUES {}", values.join(", ")));
    assert_eq!(db.affected("DELETE FROM t WHERE id % 2 = 0"), 150);
    db.reopen();
    assert_eq!(db.count("t"), 150);
    assert_eq!(db.rows("SELECT id FROM t LIMIT 2"), vec![vec![i(1)], vec![i(3)]]);
  }
 
  #[test]
  fn select_where() {
    let mut db = Db::new();
    people(&mut db);
    assert_eq!(
      db.rows("SELECT name FROM people WHERE age > 26"),
      vec![vec![t("alice")], vec![t("carol")]],
      "NULL ages are filtered out"
    );
    assert_eq!(db.rows("SELECT name FROM people WHERE age IS NULL"), vec![vec![t("dave")]]);
    assert_eq!(
      db.rows("SELECT id FROM people WHERE name = 'bob' OR age = 30"),
      vec![vec![i(1)], vec![i(2)], vec![i(3)]]
    );
    assert_eq!(db.rows("SELECT id FROM people WHERE age > 100"), Vec::<Vec<Value>>::new());
  }
 
  #[test]
  fn select_where_must_be_boolean() {
    let mut db = Db::new();
    people(&mut db);
    assert!(matches!(
      db.err("SELECT * FROM people WHERE age"),
      ExecError::Eval(EvalError::TypeMismatch { expected: "BOOLEAN", .. })
    ));
  }
 
  #[test]
  fn order_by_ascending_is_the_default() {
    let mut db = Db::new();
    people(&mut db);
    assert_eq!(
      db.rows("SELECT name FROM people ORDER BY name"),
      db.rows("SELECT name FROM people ORDER BY name ASC")
    );
    assert_eq!(
      db.rows("SELECT name FROM people ORDER BY name DESC"),
      vec![vec![t("erin")], vec![t("dave")], vec![t("carol")], vec![t("bob")], vec![t("alice")]]
    );
  }
 
  #[test]
  fn order_by_nulls_first_ascending_last_descending() {
    let mut db = Db::new();
    people(&mut db);
    assert_eq!(
      db.rows("SELECT name FROM people ORDER BY age ASC"),
      vec![vec![t("dave")], vec![t("bob")], vec![t("erin")], vec![t("alice")], vec![t("carol")]]
    );
    assert_eq!(
      db.rows("SELECT name FROM people ORDER BY age DESC"),
      vec![vec![t("alice")], vec![t("carol")], vec![t("bob")], vec![t("erin")], vec![t("dave")]]
    );
    assert_eq!(
      db.rows("SELECT name FROM people ORDER BY score DESC"),
      vec![vec![t("dave")], vec![t("bob")], vec![t("alice")], vec![t("erin")], vec![t("carol")]]
    );
    assert_eq!(
      db.rows("SELECT name FROM people ORDER BY score ASC"),
      vec![vec![t("carol")], vec![t("erin")], vec![t("alice")], vec![t("bob")], vec![t("dave")]]
    );
  }
 
  #[test]
  fn order_by_ties_keep_primary_key_order_in_both_directions() {
    let mut db = Db::new();
    people(&mut db);
    assert_eq!(
      db.rows("SELECT id FROM people WHERE age IS NOT NULL ORDER BY age ASC"),
      vec![vec![i(2)], vec![i(5)], vec![i(1)], vec![i(3)]]
    );
    assert_eq!(
      db.rows("SELECT id FROM people WHERE age IS NOT NULL ORDER BY age DESC"),
      vec![vec![i(1)], vec![i(3)], vec![i(2)], vec![i(5)]]
    );
  }
 
  #[test]
  fn order_by_multiple_keys_with_mixed_directions() {
    let mut db = Db::new();
    people(&mut db);
    assert_eq!(
      db.rows("SELECT name FROM people ORDER BY age ASC, name DESC"),
      vec![vec![t("dave")], vec![t("erin")], vec![t("bob")], vec![t("carol")], vec![t("alice")]]
    );
    assert_eq!(
      db.rows("SELECT name FROM people ORDER BY age DESC, name ASC"),
      vec![vec![t("alice")], vec![t("carol")], vec![t("bob")], vec![t("erin")], vec![t("dave")]]
    );
  }
 
  #[test]
  fn order_by_expression() {
    let mut db = Db::new();
    people(&mut db);
    assert_eq!(
      db.rows("SELECT id FROM people WHERE age IS NOT NULL ORDER BY age * -1, id DESC"),
      vec![vec![i(3)], vec![i(1)], vec![i(5)], vec![i(2)]]
    );
  }
 
  #[test]
  fn order_by_column_not_in_projection() {
    let mut db = Db::new();
    people(&mut db);
    assert_eq!(
      db.rows("SELECT name FROM people WHERE score IS NOT NULL ORDER BY score"),
      vec![vec![t("erin")], vec![t("alice")], vec![t("bob")], vec![t("dave")]]
    );
  }
 
  #[test]
  fn order_by_float_text_and_bool_columns() {
    let mut db = Db::new();
    db.run("CREATE TABLE m (id INT PRIMARY KEY, f FLOAT, s TEXT, b BOOL)");
    db.run("INSERT INTO m VALUES (1, 2.5, 'b', TRUE), (2, -1.0, 'a', FALSE), (3, 0.0, 'c', NULL)");
    assert_eq!(db.rows("SELECT id FROM m ORDER BY f"), vec![vec![i(2)], vec![i(3)], vec![i(1)]]);
    assert_eq!(db.rows("SELECT id FROM m ORDER BY s"), vec![vec![i(2)], vec![i(1)], vec![i(3)]]);
    assert_eq!(db.rows("SELECT id FROM m ORDER BY b"), vec![vec![i(3)], vec![i(2)], vec![i(1)]]);
  }
 
  #[test]
  fn order_by_ordinal_literal_is_rejected() {
    let mut db = Db::new();
    people(&mut db);
    assert!(matches!(db.err("SELECT * FROM people ORDER BY 1"), ExecError::Unsupported(_)));
    assert!(matches!(db.err("SELECT * FROM people ORDER BY 2 DESC"), ExecError::Unsupported(_)));
    assert!(matches!(db.err("SELECT * FROM people ORDER BY name, 1"), ExecError::Unsupported(_)));
    assert!(matches!(db.err("SELECT * FROM people ORDER BY -1"), ExecError::Unsupported(_)));
  }
 
  #[test]
  fn order_by_unknown_column_and_projection_alias() {
    let mut db = Db::new();
    people(&mut db);
    assert!(matches!(
      db.err("SELECT * FROM people ORDER BY zzz"),
      ExecError::Eval(EvalError::UnknownColumn { .. })
    ));
    assert!(matches!(
      db.err("SELECT age AS years FROM people ORDER BY years"),
      ExecError::Eval(EvalError::UnknownColumn { .. })
    ));
  }
 
  #[test]
  fn limit_restricts_rows() {
    let mut db = Db::new();
    people(&mut db);
    assert_eq!(db.rows("SELECT id FROM people LIMIT 2"), vec![vec![i(1)], vec![i(2)]]);
    assert_eq!(db.rows("SELECT id FROM people LIMIT 0"), Vec::<Vec<Value>>::new());
    assert_eq!(db.rows("SELECT id FROM people LIMIT 100").len(), 5);
    assert_eq!(db.rows("SELECT id FROM people LIMIT 5").len(), 5);
  }
 
  #[test]
  fn limit_applies_after_where_and_order_by() {
    let mut db = Db::new();
    people(&mut db);
    assert_eq!(
      db.rows("SELECT name FROM people WHERE age IS NOT NULL ORDER BY age DESC, name DESC LIMIT 3"),
      vec![vec![t("carol")], vec![t("alice")], vec![t("erin")]]
    );
  }
 
  #[test]
  fn limit_on_empty_table_keeps_column_names() {
    let mut db = Db::new();
    db.run("CREATE TABLE t (id INT PRIMARY KEY)");
    assert_eq!(
      db.q("SELECT * FROM t LIMIT 5"),
      QueryResult::Rows { columns: names(&["id"]), rows: vec![] }
    );
  }
 
  #[test]
  fn wildcard_returns_all_columns_in_schema_order() {
    let mut db = Db::new();
    people(&mut db);
    assert_eq!(db.columns("SELECT * FROM people"), names(&["id", "name", "age", "score"]));
    assert_eq!(
      db.rows("SELECT * FROM people WHERE id = 1"),
      vec![vec![i(1), t("alice"), i(30), f(1.5)]]
    );
  }
 
  #[test]
  fn qualified_wildcard_on_single_table() {
    let mut db = Db::new();
    people(&mut db);
    assert_eq!(db.columns("SELECT people.* FROM people"), names(&["id", "name", "age", "score"]));
    assert_eq!(db.columns("SELECT p.* FROM people p"), names(&["id", "name", "age", "score"]));
  }
 
  #[test]
  fn explicit_columns_and_reordering() {
    let mut db = Db::new();
    people(&mut db);
    assert_eq!(db.columns("SELECT name, id FROM people"), names(&["name", "id"]));
    assert_eq!(
      db.rows("SELECT name, id FROM people WHERE id = 2"),
      vec![vec![t("bob"), i(2)]]
    );
    assert_eq!(db.columns("SELECT id, id FROM people"), names(&["id", "id"]));
  }
 
  #[test]
  fn column_names_come_from_alias_or_column_or_placeholder() {
    let mut db = Db::new();
    people(&mut db);
    assert_eq!(
      db.columns("SELECT name AS n, age a, id, people.score, age + 1, 7, age + 1 AS next FROM people"),
      names(&["n", "a", "id", "score", "?column?", "?column?", "next"])
    );
  }
 
  #[test]
  fn expressions_in_the_projection_are_evaluated() {
    let mut db = Db::new();
    people(&mut db);
    assert_eq!(
      db.rows("SELECT age + 1, score * 2, name = 'bob', age IS NULL FROM people WHERE id <= 2"),
      vec![
        vec![i(31), f(3.0), Value::Bool(false), Value::Bool(false)],
        vec![i(26), f(5.0), Value::Bool(true), Value::Bool(false)],
      ]
    );
  }
 
  #[test]
  fn projection_errors_surface() {
    let mut db = Db::new();
    people(&mut db);
    assert!(matches!(
      db.err("SELECT zzz FROM people"),
      ExecError::Eval(EvalError::UnknownColumn { .. })
    ));
    assert!(matches!(
      db.err("SELECT age / 0 FROM people WHERE id = 1"),
      ExecError::Eval(EvalError::DivisionByZero)
    ));
    assert!(matches!(
      db.err("SELECT nope.* FROM people"),
      ExecError::Eval(EvalError::UnknownTable { .. })
    ));
  }
 
  #[test]
  fn projection_error_in_unselected_row_does_not_fire() {
    let mut db = Db::new();
    people(&mut db);
    assert_eq!(
      db.rows("SELECT 10 / (age - 25) FROM people WHERE age = 30 ORDER BY id"),
      vec![vec![i(2)], vec![i(2)]]
    );
  }
 
  #[test]
  fn qualified_column_references_in_single_table_select() {
    let mut db = Db::new();
    people(&mut db);
    assert_eq!(
      db.rows("SELECT people.name FROM people WHERE people.id = 1"),
      vec![vec![t("alice")]]
    );
    // an alias replaces the table name in scope
    assert!(matches!(
      db.err("SELECT people.name FROM people p"),
      ExecError::Eval(EvalError::UnknownTable { .. })
    ));
    assert_eq!(db.rows("SELECT p.name FROM people p WHERE p.id = 1"), vec![vec![t("alice")]]);
  }
 
  #[test]
  fn inner_join_with_aliases() {
    let mut db = Db::new();
    join_fixture(&mut db);
    assert_eq!(
      db.q("SELECT u.name, o.oid, o.amount FROM users u JOIN orders o ON u.id = o.user_id"),
      QueryResult::Rows {
        columns: names(&["name", "oid", "amount"]),
        rows: vec![
          vec![t("ann"), i(10), i(100)],
          vec![t("ann"), i(11), i(50)],
          vec![t("ben"), i(12), i(75)],
        ],
      }
    );
  }
 
  #[test]
  fn inner_join_without_aliases_and_with_inner_keyword() {
    let mut db = Db::new();
    join_fixture(&mut db);
    let a = db.rows("SELECT users.name, orders.oid FROM users JOIN orders ON users.id = orders.user_id");
    let b = db.rows("SELECT users.name, orders.oid FROM users INNER JOIN orders ON users.id = orders.user_id");
    assert_eq!(a, b);
    assert_eq!(a.len(), 3);
  }
 
  #[test]
  fn join_drops_unmatched_and_null_keys() {
    let mut db = Db::new();
    join_fixture(&mut db);
    let rows = db.rows("SELECT o.oid FROM users u JOIN orders o ON u.id = o.user_id ORDER BY o.oid");
    assert_eq!(rows, vec![vec![i(10)], vec![i(11)], vec![i(12)]]);
  }
 
  #[test]
  fn join_with_no_matches_is_empty_but_keeps_column_names() {
    let mut db = Db::new();
    join_fixture(&mut db);
    assert_eq!(
      db.q("SELECT u.name, o.oid FROM users u JOIN orders o ON u.id = o.oid"),
      QueryResult::Rows { columns: names(&["name", "oid"]), rows: vec![] }
    );
  }
 
  #[test]
  fn join_against_empty_table() {
    let mut db = Db::new();
    join_fixture(&mut db);
    db.run("CREATE TABLE empty (id INT PRIMARY KEY)");
    assert_eq!(db.rows("SELECT * FROM users u JOIN empty e ON u.id = e.id").len(), 0);
    assert_eq!(db.rows("SELECT * FROM empty e JOIN users u ON u.id = e.id").len(), 0);
  }
 
  #[test]
  fn join_on_true_is_a_cross_product() {
    let mut db = Db::new();
    join_fixture(&mut db);
    assert_eq!(db.rows("SELECT * FROM users u JOIN notes n ON TRUE").len(), 3 * 2);
  }
 
  #[test]
  fn join_where_order_by_and_limit() {
    let mut db = Db::new();
    join_fixture(&mut db);
    assert_eq!(
      db.rows(
        "SELECT u.name, o.amount FROM users u JOIN orders o ON u.id = o.user_id \
         WHERE o.amount >= 50 ORDER BY o.amount DESC LIMIT 2"
      ),
      vec![vec![t("ann"), i(100)], vec![t("ben"), i(75)]]
    );
  }
 
  #[test]
  fn join_where_can_reference_both_sides() {
    let mut db = Db::new();
    join_fixture(&mut db);
    assert_eq!(
      db.rows(
        "SELECT o.oid FROM users u JOIN orders o ON u.id = o.user_id \
         WHERE u.name = 'ann' AND o.amount < 100"
      ),
      vec![vec![i(11)]]
    );
  }
 
  #[test]
  fn three_way_join() {
    let mut db = Db::new();
    join_fixture(&mut db);
    assert_eq!(
      db.rows(
        "SELECT u.name, o.oid, n.note FROM users u \
         JOIN orders o ON u.id = o.user_id \
         JOIN notes n ON n.oid = o.oid"
      ),
      vec![
        vec![t("ann"), i(10), t("gift")],
        vec![t("ben"), i(12), t("rush")],
      ]
    );
  }
 
  #[test]
  fn later_on_clause_can_reference_any_earlier_table() {
    let mut db = Db::new();
    join_fixture(&mut db);
    assert_eq!(
      db.rows(
        "SELECT n.note FROM users u \
         JOIN orders o ON u.id = o.user_id \
         JOIN notes n ON n.oid = o.oid AND u.name = 'ann'"
      ),
      vec![vec![t("gift")]]
    );
  }
 
  #[test]
  fn on_clause_referencing_a_later_table_is_rejected() {
    let mut db = Db::new();
    join_fixture(&mut db);
    assert!(matches!(
      db.err(
        "SELECT * FROM users u \
         JOIN orders o ON o.oid = n.oid \
         JOIN notes n ON n.oid = o.oid"
      ),
      ExecError::Eval(EvalError::UnknownTable { .. })
    ));
  }
 
  #[test]
  fn self_join_with_aliases() {
    let mut db = Db::new();
    db.run(
      "CREATE TABLE emp (id INT PRIMARY KEY, name TEXT, mgr INT);
       INSERT INTO emp VALUES (1, 'boss', NULL), (2, 'w1', 1), (3, 'w2', 1), (4, 'w3', 2);",
    );
    assert_eq!(
      db.q("SELECT e.name, m.name FROM emp e JOIN emp m ON e.mgr = m.id ORDER BY e.id"),
      QueryResult::Rows {
        columns: names(&["name", "name"]),
        rows: vec![
          vec![t("w1"), t("boss")],
          vec![t("w2"), t("boss")],
          vec![t("w3"), t("w1")],
        ],
      }
    );
  }
 
  #[test]
  fn self_join_without_aliases_is_rejected() {
    let mut db = Db::new();
    db.run("CREATE TABLE emp (id INT PRIMARY KEY, mgr INT)");
    assert!(matches!(
      db.err("SELECT * FROM emp JOIN emp ON emp.mgr = emp.id"),
      ExecError::Eval(EvalError::DuplicateTable { .. })
    ));
  }
 
  #[test]
  fn same_alias_used_twice_is_rejected() {
    let mut db = Db::new();
    join_fixture(&mut db);
    assert!(matches!(
      db.err("SELECT * FROM users x JOIN orders x ON x.id = x.oid"),
      ExecError::Eval(EvalError::DuplicateTable { .. })
    ));
  }
 
  #[test]
  fn ambiguous_column_in_projection() {
    let mut db = Db::new();
    db.run("CREATE TABLE a (id INT PRIMARY KEY, v INT); CREATE TABLE b (id INT PRIMARY KEY, v INT);");
    match db.err("SELECT id FROM a JOIN b ON a.id = b.id") {
      ExecError::Eval(EvalError::AmbiguousColumn { table, column }) => {
        assert_eq!(table, None);
        assert_eq!(column, "id");
      }
      other => panic!("unexpected {other:?}"),
    }
  }
 
  #[test]
  fn ambiguous_column_in_on_where_and_order_by() {
    let mut db = Db::new();
    db.run("CREATE TABLE a (id INT PRIMARY KEY, v INT); CREATE TABLE b (id INT PRIMARY KEY, v INT);");
    assert!(matches!(
      db.err("SELECT a.id FROM a JOIN b ON v = v"),
      ExecError::Eval(EvalError::AmbiguousColumn { .. })
    ));
    assert!(matches!(
      db.err("SELECT a.id FROM a JOIN b ON a.id = b.id WHERE v > 1"),
      ExecError::Eval(EvalError::AmbiguousColumn { .. })
    ));
    assert!(matches!(
      db.err("SELECT a.id FROM a JOIN b ON a.id = b.id ORDER BY v"),
      ExecError::Eval(EvalError::AmbiguousColumn { .. })
    ));
  }
 
  #[test]
  fn qualifying_resolves_ambiguity() {
    let mut db = Db::new();
    db.run(
      "CREATE TABLE a (id INT PRIMARY KEY, v INT);
       CREATE TABLE b (id INT PRIMARY KEY, v INT);
       INSERT INTO a VALUES (1, 10); INSERT INTO b VALUES (1, 20);",
    );
    assert_eq!(
      db.rows("SELECT a.v, b.v, a.id FROM a JOIN b ON a.id = b.id"),
      vec![vec![i(10), i(20), i(1)]]
    );
  }
 
  #[test]
  fn unambiguous_unqualified_columns_work_in_joins() {
    let mut db = Db::new();
    join_fixture(&mut db);
    assert_eq!(
      db.rows("SELECT name, amount FROM users u JOIN orders o ON u.id = o.user_id WHERE amount = 75"),
      vec![vec![t("ben"), i(75)]]
    );
  }
 
  #[test]
  fn wildcard_over_a_join_concatenates_all_columns() {
    let mut db = Db::new();
    join_fixture(&mut db);
    assert_eq!(
      db.q("SELECT * FROM users u JOIN orders o ON u.id = o.user_id WHERE o.oid = 12"),
      QueryResult::Rows {
        columns: names(&["id", "name", "oid", "user_id", "amount"]),
        rows: vec![vec![i(2), t("ben"), i(12), i(2), i(75)]],
      }
    );
  }
 
  #[test]
  fn qualified_wildcards_over_a_join() {
    let mut db = Db::new();
    join_fixture(&mut db);
    let on = "FROM users u JOIN orders o ON u.id = o.user_id JOIN notes n ON n.oid = o.oid WHERE o.oid = 12";
 
    assert_eq!(
      db.q(&format!("SELECT u.* {on}")),
      QueryResult::Rows { columns: names(&["id", "name"]), rows: vec![vec![i(2), t("ben")]] }
    );
    assert_eq!(
      db.q(&format!("SELECT o.* {on}")),
      QueryResult::Rows {
        columns: names(&["oid", "user_id", "amount"]),
        rows: vec![vec![i(12), i(2), i(75)]],
      }
    );
    assert_eq!(
      db.q(&format!("SELECT n.* {on}")),
      QueryResult::Rows {
        columns: names(&["nid", "oid", "note"]),
        rows: vec![vec![i(2), i(12), t("rush")]],
      }
    );
  }
 
  #[test]
  fn qualified_wildcard_is_case_insensitive_and_mixes_with_expressions() {
    let mut db = Db::new();
    join_fixture(&mut db);
    assert_eq!(
      db.q("SELECT O.*, u.name AS who FROM users u JOIN orders o ON u.id = o.user_id WHERE o.oid = 12"),
      QueryResult::Rows {
        columns: names(&["oid", "user_id", "amount", "who"]),
        rows: vec![vec![i(12), i(2), i(75), t("ben")]],
      }
    );
  }
 
  #[test]
  fn qualified_wildcard_with_unknown_alias_in_join() {
    let mut db = Db::new();
    join_fixture(&mut db);
    assert!(matches!(
      db.err("SELECT users.* FROM users u JOIN orders o ON u.id = o.user_id"),
      ExecError::Eval(EvalError::UnknownTable { .. })
    ));
  }
 
  #[test]
  fn repeated_and_reordered_wildcards() {
    let mut db = Db::new();
    join_fixture(&mut db);
    assert_eq!(
      db.q("SELECT o.amount, u.*, u.id FROM users u JOIN orders o ON u.id = o.user_id WHERE o.oid = 12"),
      QueryResult::Rows {
        columns: names(&["amount", "id", "name", "id"]),
        rows: vec![vec![i(75), i(2), t("ben"), i(2)]],
      }
    );
  }
 
  #[test]
  fn join_on_must_be_boolean() {
    let mut db = Db::new();
    join_fixture(&mut db);
    assert!(matches!(
      db.err("SELECT * FROM users u JOIN orders o ON u.id"),
      ExecError::Eval(EvalError::TypeMismatch { expected: "BOOLEAN", .. })
    ));
  }
 
  #[test]
  fn join_on_with_unknown_column() {
    let mut db = Db::new();
    join_fixture(&mut db);
    assert!(matches!(
      db.err("SELECT * FROM users u JOIN orders o ON u.zzz = o.user_id"),
      ExecError::Eval(EvalError::UnknownColumn { .. })
    ));
  }
 
  #[test]
  fn join_with_missing_table() {
    let mut db = Db::new();
    join_fixture(&mut db);
    assert!(is_table_or_catalog_err(
      &db.err("SELECT * FROM users u JOIN nope n ON u.id = n.id")
    ));
  }
 
  #[test]
  fn join_order_by_stability_follows_left_then_right_scan_order() {
    let mut db = Db::new();
    join_fixture(&mut db);
    assert_eq!(
      db.rows("SELECT o.oid FROM users u JOIN orders o ON u.id = o.user_id ORDER BY u.name DESC"),
      vec![vec![i(12)], vec![i(10)], vec![i(11)]]
    );
  }
 
  #[test]
  fn join_survives_reopen() {
    let mut db = Db::new();
    join_fixture(&mut db);
    db.reopen();
    assert_eq!(
      db.rows("SELECT u.name, o.oid FROM users u JOIN orders o ON u.id = o.user_id").len(),
      3
    );
  }
 
  fn col0() -> Vec<(BoundExpr, bool)> {
    vec![(BoundExpr::Column(0), false)]
  }
 
  #[test]
  fn sort_rows_mixed_type_key_is_an_error() {
    let rows = vec![vec![i(1)], vec![t("a")]];
    match sort_rows(rows, &col0()) {
      Err(ExecError::Eval(EvalError::ComparisonTypeMismatch { left, right })) => {
        assert_eq!(left, DataType::Int);
        assert_eq!(right, DataType::Text);
      }
      other => panic!("unexpected {other:?}"),
    }
  }
 
  #[test]
  fn sort_rows_rejects_every_incompatible_pairing() {
    let samples = [i(1), f(1.0), t("a"), Value::Bool(true)];
    for a in &samples {
      for b in &samples {
        let rows = vec![vec![a.clone()], vec![b.clone()]];
        let compatible = a.data_type() == b.data_type()
          || matches!(
            (a.data_type(), b.data_type()),
            (Some(DataType::Int), Some(DataType::Float)) | (Some(DataType::Float), Some(DataType::Int))
          );
        assert_eq!(sort_rows(rows, &col0()).is_ok(), compatible, "{a:?} vs {b:?}");
      }
    }
  }
 
  #[test]
  fn sort_rows_allows_int_and_float_mixed_numerically() {
    let rows = vec![vec![i(3)], vec![f(1.5)], vec![i(2)], vec![f(2.5)]];
    assert_eq!(
      sort_rows(rows, &col0()).unwrap(),
      vec![vec![f(1.5)], vec![i(2)], vec![f(2.5)], vec![i(3)]]
    );
  }
 
  #[test]
  fn sort_rows_nulls_do_not_trigger_type_mismatch() {
    let rows = vec![vec![n()], vec![i(2)], vec![n()], vec![i(1)]];
    assert_eq!(
      sort_rows(rows, &col0()).unwrap(),
      vec![vec![n()], vec![n()], vec![i(1)], vec![i(2)]]
    );
  }
 
  #[test]
  fn sort_rows_mismatch_is_detected_per_key_even_if_first_key_decides_order() {
    let rows = vec![vec![i(1), i(1)], vec![i(2), t("x")]];
    let specs = vec![(BoundExpr::Column(0), false), (BoundExpr::Column(1), false)];
    assert!(matches!(
      sort_rows(rows, &specs),
      Err(ExecError::Eval(EvalError::ComparisonTypeMismatch { .. }))
    ));
  }
 
  #[test]
  fn sort_rows_descending_puts_nulls_last_and_is_stable() {
    let rows = vec![
      vec![i(1), t("first")],
      vec![n(), t("null")],
      vec![i(1), t("second")],
      vec![i(2), t("big")],
    ];
    let out = sort_rows(rows, &[(BoundExpr::Column(0), true)]).unwrap();
    assert_eq!(
      out,
      vec![
        vec![i(2), t("big")],
        vec![i(1), t("first")],
        vec![i(1), t("second")],
        vec![n(), t("null")],
      ]
    );
  }
 
  #[test]
  fn sort_rows_empty_and_single() {
    assert!(sort_rows(vec![], &col0()).unwrap().is_empty());
    assert_eq!(sort_rows(vec![vec![i(1)]], &col0()).unwrap(), vec![vec![i(1)]]);
  }
 
  #[test]
  fn cmp_values_ordering() {
    assert_eq!(cmp_values(&n(), &n()), Ordering::Equal);
    assert_eq!(cmp_values(&n(), &i(0)), Ordering::Less);
    assert_eq!(cmp_values(&i(0), &n()), Ordering::Greater);
    assert_eq!(cmp_values(&i(1), &i(2)), Ordering::Less);
    assert_eq!(cmp_values(&i(1), &f(1.0)), Ordering::Equal);
    assert_eq!(cmp_values(&f(1.5), &i(1)), Ordering::Greater);
    assert_eq!(cmp_values(&t("a"), &t("b")), Ordering::Less);
    assert_eq!(cmp_values(&Value::Bool(false), &Value::Bool(true)), Ordering::Less);
    assert_eq!(cmp_values(&i(1), &t("a")), Ordering::Equal);
  }
 
  #[test]
  fn cmp_values_float_uses_total_order() {
    assert_eq!(cmp_values(&f(f64::NAN), &f(1.0)), Ordering::Greater);
    assert_eq!(cmp_values(&f(-0.0), &f(0.0)), Ordering::Less);
    assert_eq!(cmp_values(&f(f64::NEG_INFINITY), &f(f64::MIN)), Ordering::Less);
  }
 
  #[test]
  fn infer_expr_name_rules() {
    assert_eq!(
      infer_expr_name(&Expr::ColumnRef { table: Some("t".into()), column: "c".into() }),
      "c"
    );
    assert_eq!(
      infer_expr_name(&Expr::ColumnRef { table: None, column: "c".into() }),
      "c"
    );
    assert_eq!(infer_expr_name(&Expr::Literal(Value::Int(1))), "?column?");
  }
 
  #[test]
  fn exec_error_display_and_source() {
    assert_eq!(ExecError::AlreadyInTransaction.to_string(), "transaction is already active");
    assert_eq!(ExecError::NoActiveTransaction.to_string(), "no active transaction");
    assert_eq!(
      ExecError::ColumnCountMismatch { expected: 2, got: 3 }.to_string(),
      "column count mismatch: expected 2, got 3"
    );
    assert_eq!(
      ExecError::DuplicateColumn("a".into()).to_string(),
      "duplicate column 'a' in INSERT"
    );
    assert_eq!(
      ExecError::PrimaryKeyUpdateNotSupported.to_string(),
      "updating primary key columns is not supported"
    );
    assert_eq!(
      ExecError::Unsupported("x".into()).to_string(),
      "unsupported operation: x"
    );
 
    let wrapped: ExecError = EvalError::DivisionByZero.into();
    assert_eq!(wrapped.to_string(), "division by zero");
    assert!(wrapped.source().is_some());
    assert!(ExecError::NoActiveTransaction.source().is_none());
    assert!(ExecError::Unsupported("x".into()).source().is_none());
  }
 
  #[test]
  fn query_result_equality() {
    assert_eq!(QueryResult::Ok, QueryResult::Ok);
    assert_ne!(QueryResult::Affected(1), QueryResult::Affected(2));
    assert_ne!(QueryResult::Ok, QueryResult::Affected(0));
  }
}
