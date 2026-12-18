use std::{error::Error, fmt, ops::Bound};

use crate::{storage::{btree::{BTree, BTreeError}, paging::buffer_pool::{BufferPool, PoolError}}, tables::{catalog::{self, CatalogError}, schema::Schema, value::{Value, ValueError, decode_row, encode_row}}};

#[derive(Debug)]
pub enum TableError {
  Catalog(CatalogError),
  BTree(BTreeError),
  Value(ValueError),
  Pool(PoolError),
  DuplicateKey,
  KeyNotFound,
}

pub type Result<T> = std::result::Result<T, TableError>;

impl fmt::Display for TableError {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    match self {
      TableError::Catalog(e) => write!(f, "catalog error: {e}"),
      TableError::BTree(e) => write!(f, "btree error: {e}"),
      TableError::Value(e) => write!(f, "value error: {e}"),
      TableError::Pool(e) => write!(f, "buffer pool error: {e}"),
      TableError::DuplicateKey => write!(f, "duplicate primary key"),
      TableError::KeyNotFound => write!(f, "primary key not found"),
    }
  }
}

impl Error for TableError {
  fn source(&self) -> Option<&(dyn Error + 'static)> {
    match self {
      TableError::Catalog(e) => Some(e),
      TableError::BTree(e) => Some(e),
      TableError::Value(e) => Some(e),
      TableError::Pool(e) => Some(e),
      TableError::DuplicateKey | TableError::KeyNotFound => None,
    }
  }
}

impl From<CatalogError> for TableError {
  fn from(e: CatalogError) -> Self {
    Self::Catalog(e)
  }
}

impl From<BTreeError> for TableError {
  fn from(e: BTreeError) -> Self {
    Self::BTree(e)
  }
}

impl From<ValueError> for TableError {
  fn from(e: ValueError) -> Self {
    Self::Value(e)
  }
}

impl From<PoolError> for TableError {
  fn from(e: PoolError) -> Self {
    match e {
      PoolError::Pager(pager_err) => Self::BTree(BTreeError::Pager(pager_err)),
      other => Self::Pool(other),
    }
  }
}

pub fn split_row(schema: &Schema, row: &[Value]) -> Result<(Vec<u8>, Vec<u8>)> {
  let expected_len = schema.columns().len();
  if row.len() != expected_len {
    return Err(ValueError::ColumnCountMismatch {
      expected: expected_len,
      got: row.len(),
    }
               .into());
  }

  let pk_idx = schema.pk_index();
  let key_bytes = row[pk_idx].encode_key(schema.pk_type())?;

  let mut non_pk_values = Vec::with_capacity(expected_len.saturating_sub(1));
  for (idx, val) in row.iter().enumerate() {
    if idx != pk_idx {
      non_pk_values.push(val.clone());
    }
  }

  let value_types = schema.value_types();
  let val_bytes = encode_row(&non_pk_values, &value_types)?;

  Ok((key_bytes, val_bytes))
}

pub fn join_row(schema: &Schema, key_bytes: &[u8], val_bytes: &[u8]) -> Result<Vec<Value>> {
  let pk_val = Value::decode_key(key_bytes, schema.pk_type())?;
  let value_types = schema.value_types();
  let mut row = decode_row(val_bytes, &value_types)?;

  let pk_idx = schema.pk_index();
  row.insert(pk_idx, pk_val);

  Ok(row)
}

fn encode_bound(bound: Bound<&Value>, pk_ty: crate::tables::value::DataType) -> Result<Bound<Vec<u8>>> {
  match bound {
    Bound::Unbounded => Ok(Bound::Unbounded),
    Bound::Included(v) => v.encode_key(pk_ty).map(Bound::Included).map_err(Into::into),
    Bound::Excluded(v) => v.encode_key(pk_ty).map(Bound::Excluded).map_err(Into::into),
  }
}

type KeyBounds = (Bound<Vec<u8>>, Bound<Vec<u8>>);

fn encode_bounds(
  start: Bound<&Value>,
  end: Bound<&Value>,
  pk_ty: crate::tables::value::DataType,
) -> Result<KeyBounds> {
  Ok((encode_bound(start, pk_ty)?, encode_bound(end, pk_ty)?))
}

fn as_slice_bounds<'a>(
  start: &'a Bound<Vec<u8>>,
  end: &'a Bound<Vec<u8>>,
) -> (Bound<&'a [u8]>, Bound<&'a [u8]>) {
  (
    start.as_ref().map(Vec::as_slice),
    end.as_ref().map(Vec::as_slice),
  )
}

/// Open one per statement and don't hold it across DROP TABLE.
#[derive(Debug, Clone)]
pub struct Table {
  name: String,
  schema: Schema,
}

impl Table {
  pub fn open(pool: &mut BufferPool, name: &str) -> Result<Self> {
    let entry = catalog::get_table(pool, name)?.ok_or_else(|| {
      CatalogError::TableNotFound {
        name: name.to_owned(),
      }
    })?;

    Ok(Self {
      name: entry.name,
      schema: entry.schema,
    })
  }

  pub fn name(&self) -> &str {
    &self.name
  }

  pub fn schema(&self) -> &Schema {
    &self.schema
  }

  fn table_root(pool: &mut BufferPool, name: &str) -> catalog::Result<u64> {
    let entry = catalog::get_table(pool, name)?
      .ok_or_else(|| CatalogError::TableNotFound { name: name.to_owned() })?;
    Ok(entry.root)
  }

  pub fn root(&self, pool: &mut BufferPool) -> Result<u64> {
    Self::table_root(pool, &self.name).map_err(TableError::from)
  }
  
  pub fn insert(&self, pool: &mut BufferPool, row: &[Value]) -> Result<()> {
    let (key_bytes, val_bytes) = split_row(&self.schema, row)?;
    let table_name = self.name.clone();

    catalog::with_txn(pool, |pool| {
      let current_root = Self::table_root(pool, &table_name)?;
      
      let mut tree = BTree::open(current_root);
      if tree.get(pool, &key_bytes)?.is_some() {
        return Err(CatalogError::CorruptEntry("duplicate key"));
      }
      
      tree.insert(pool, &key_bytes, &val_bytes)?;
      let tree_root = tree.root();
      if tree_root != current_root {
        catalog::update_root(pool, &table_name, tree_root)?;
      }

      Ok(())
    }).map_err(|err| match err {
      CatalogError::CorruptEntry("duplicate key") => TableError::DuplicateKey,
      other => TableError::Catalog(other),
    })
  }

  pub fn get(&self, pool: &mut BufferPool, pk: &Value) -> Result<Option<Vec<Value>>> {
    let key_bytes = pk.encode_key(self.schema.pk_type())?;
    let tree = BTree::open(self.root(pool)?);
    match tree.get(pool, &key_bytes)? {
      Some(val_bytes) => Ok(Some(join_row(&self.schema, &key_bytes, &val_bytes)?)),
      None => Ok(None),
    }
  }

  pub fn scan(&self, pool: &mut BufferPool) -> Result<Vec<Vec<Value>>> {
    let tree = BTree::open(self.root(pool)?);
    let entries = tree.scan_all(pool)?;
    let mut rows = Vec::with_capacity(entries.len());
    for (k, v) in entries {
      rows.push(join_row(&self.schema, &k, &v)?);
    }

    Ok(rows)
  }

  pub fn range(
    &self,
    pool: &mut BufferPool,
    start: Bound<&Value>,
    end: Bound<&Value>,
  ) -> Result<Vec<Vec<Value>>> {
    let (encoded_start, encoded_end) = encode_bounds(start, end, self.schema.pk_type())?;
    let (s, e) = as_slice_bounds(&encoded_start, &encoded_end);

    let tree = BTree::open(self.root(pool)?);
    let entries = tree.range(pool, s, e)?;
    let mut rows = Vec::with_capacity(entries.len());
    for (k, v) in entries {
      rows.push(join_row(&self.schema, &k, &v)?);
    }
    
    Ok(rows)
  }

  pub fn delete(&self, pool: &mut BufferPool, pk: &Value) -> Result<bool> {
    let key_bytes = pk.encode_key(self.schema.pk_type())?;
    let table_name = self.name.clone();

    catalog::with_txn(pool, |pool| {
      let current_root = Self::table_root(pool, &table_name)?;
      
      let mut tree = BTree::open(current_root);
      let removed = tree.delete(pool, &key_bytes)?.is_some();
      let tree_root = tree.root();
      if removed && tree_root != current_root {
        catalog::update_root(pool, &table_name, tree_root)?;
      }

      Ok(removed)
    }).map_err(TableError::Catalog)
  }

  pub fn update(&self, pool: &mut BufferPool, pk: &Value, new_row: &[Value]) -> Result<()> {
    let old_key = pk.encode_key(self.schema.pk_type())?;
    let (new_key, new_val) = split_row(&self.schema, new_row)?;
    let table_name = self.name.clone();

    catalog::with_txn(pool, |pool| {
      let current_root = Self::table_root(pool, &table_name)?;
      
      let mut tree = BTree::open(current_root);
      if tree.get(pool, &old_key)?.is_none() {
        return Err(CatalogError::CorruptEntry("key not found"));
      }

      if old_key == new_key {
        tree.insert(pool, &new_key, &new_val)?;
      } else {
        if tree.get(pool, &new_key)?.is_some() {
          return Err(CatalogError::CorruptEntry("duplicate key"));
        }
        tree.delete(pool, &old_key)?;
        tree.insert(pool, &new_key, &new_val)?;
      }

      let tree_root = tree.root();
      if tree_root != current_root {
        catalog::update_root(pool, &table_name, tree_root)?;
      }

      Ok(())
    }).map_err(|err| match err {
      CatalogError::CorruptEntry("key not found") => TableError::KeyNotFound,
      CatalogError::CorruptEntry("duplicate key") => TableError::DuplicateKey,
      other => TableError::Catalog(other),
    })
  }
}

#[cfg(test)]
mod tests {
  use std::{path::PathBuf, sync::atomic::{AtomicU64, Ordering}};

  use super::*;
  use crate::{storage::{btree::MAX_KEY_LEN, paging::pager::Pager}, tables::{catalog::create_table, schema::Column, value::DataType}};

  struct TempDb(PathBuf);

  impl TempDb {
    fn new() -> Self {
      static NEXT: AtomicU64 = AtomicU64::new(0);
      let n = NEXT.fetch_add(1, Ordering::Relaxed);
      let path = std::env::temp_dir().join(format!("table-test-{}-{n}.db", std::process::id()));
      let _ = std::fs::remove_file(&path);
      Self(path)
    }

    fn open(&self) -> BufferPool {
      BufferPool::new(Pager::open(&self.0).unwrap(), 64)
    }
  }

  impl Drop for TempDb {
    fn drop(&mut self) {
      let _ = std::fs::remove_file(&self.0);
      let _ = std::fs::remove_file(Pager::wal_path(&self.0));
    }
  }

  fn schema_at(pk_pos: usize, pk_type: DataType) -> Schema {
    let mut cols = vec![
      Column::new("a".into(), DataType::Text, false),
      Column::new("b".into(), DataType::Int, false),
    ];
    cols.insert(pk_pos, Column::new("pk".into(), pk_type, true));
    Schema::new(cols).unwrap()
  }

  fn row_at(pk_pos: usize, pk_val: Value, a: &str, b: i64) -> Vec<Value> {
    let mut r = vec![Value::Text(a.into()), Value::Int(b)];
    r.insert(pk_pos, pk_val);
    r
  }

  #[test]
  fn split_and_join_all_pk_positions_and_rejections() {
    for pk_pos in 0..3 {
      let schema = schema_at(pk_pos, DataType::Int);
      let row = row_at(pk_pos, Value::Int(7), "hello", 99);
      let (k, v) = split_row(&schema, &row).unwrap();
      assert_eq!(join_row(&schema, &k, &v).unwrap(), row, "pk_pos={pk_pos}");
    }

    let schema = schema_at(1, DataType::Int);

    assert!(matches!(
      split_row(&schema, &[Value::Int(1)]),
      Err(TableError::Value(ValueError::ColumnCountMismatch { expected: 3, got: 1 }))
    ));

    assert!(matches!(
      split_row(&schema, &row_at(1, Value::Null, "x", 1)),
      Err(TableError::Value(ValueError::NullPrimaryKey))
    ));

    assert!(matches!(
      split_row(&schema, &row_at(1, Value::Text("1".into()), "x", 1)),
      Err(TableError::Value(ValueError::TypeMismatch { .. }))
    ));

    let mut bad_non_pk = row_at(1, Value::Int(1), "x", 1);
    bad_non_pk[2] = Value::Bool(true);
    assert!(matches!(
      split_row(&schema, &bad_non_pk),
      Err(TableError::Value(ValueError::TypeMismatch {
        expected: DataType::Int,
        got: Some(DataType::Bool),
      }))
    ));

    let text_schema = schema_at(0, DataType::Text);
    assert!(matches!(
      split_row(&text_schema, &row_at(0, Value::Text("k".repeat(MAX_KEY_LEN + 1)), "x", 1)),
      Err(TableError::Value(ValueError::KeyTooLarge { .. }))
    ));
  }

  #[test]
  fn insert_get_duplicate_and_missing() {
    let db = TempDb::new();
    let mut pool = db.open();
    create_table(&mut pool, "t", schema_at(0, DataType::Int)).unwrap();

    let tbl = Table::open(&mut pool, "t").unwrap();
    assert_eq!(tbl.get(&mut pool, &Value::Int(1)).unwrap(), None);

    let r1 = row_at(0, Value::Int(1), "one", 10);
    tbl.insert(&mut pool, &r1).unwrap();
    assert_eq!(tbl.get(&mut pool, &Value::Int(1)).unwrap(), Some(r1.clone()));

    let r1_dup = row_at(0, Value::Int(1), "changed", 999);
    assert!(matches!(tbl.insert(&mut pool, &r1_dup), Err(TableError::DuplicateKey)));
    assert_eq!(tbl.get(&mut pool, &Value::Int(1)).unwrap(), Some(r1.clone()));
    assert_eq!(tbl.scan(&mut pool).unwrap(), vec![r1]);
  }

  #[test]
  fn scan_sorted_with_negative_ints_and_text_pk_and_range_bounds() {
    let db = TempDb::new();
    let mut pool = db.open();
    create_table(&mut pool, "ints", schema_at(1, DataType::Int)).unwrap();

    let tbl = Table::open(&mut pool, "ints").unwrap();
    let keys = [-50i64, -5, 0, 5, 50];
    for &k in &keys {
      tbl.insert(&mut pool, &row_at(1, Value::Int(k), &format!("v{k}"), k)).unwrap();
    }

    let scanned = tbl.scan(&mut pool).unwrap();
    let got_keys: Vec<i64> = scanned
      .iter()
      .map(|r| match r[1] {
        Value::Int(n) => n,
        ref other => panic!("expected Int, got {other:?}"),
      })
      .collect();
    assert_eq!(got_keys, vec![-50, -5, 0, 5, 50]);

    let ranged = tbl
      .range(
        &mut pool,
        Bound::Included(&Value::Int(-5)),
        Bound::Excluded(&Value::Int(50)),
      )
      .unwrap();
    let ranged_keys: Vec<i64> = ranged
      .iter()
      .map(|r| match r[1] {
        Value::Int(n) => n,
        ref other => panic!("expected Int, got {other:?}"),
      })
      .collect();
    assert_eq!(ranged_keys, vec![-5, 0, 5]);

    create_table(&mut pool, "words", schema_at(0, DataType::Text)).unwrap();
    let words = Table::open(&mut pool, "words").unwrap();
    for w in ["", "banana", "apple", "cherry"] {
      words.insert(&mut pool, &row_at(0, Value::Text(w.into()), w, 1)).unwrap();
    }
    let word_pks: Vec<String> = words
      .scan(&mut pool)
      .unwrap()
      .into_iter()
      .map(|r| match &r[0] {
        Value::Text(s) => s.clone(),
        other => panic!("expected Text, got {other:?}"),
      })
      .collect();
    assert_eq!(word_pks, vec!["", "apple", "banana", "cherry"]);
  }

  #[test]
  fn delete_and_update_same_changed_and_colliding_key() {
    let db = TempDb::new();
    let mut pool = db.open();
    create_table(&mut pool, "t", schema_at(0, DataType::Int)).unwrap();

    let tbl = Table::open(&mut pool, "t").unwrap();
    let r1 = row_at(0, Value::Int(1), "a", 1);
    let r2 = row_at(0, Value::Int(2), "b", 2);
    tbl.insert(&mut pool, &r1).unwrap();
    tbl.insert(&mut pool, &r2).unwrap();

    assert!(matches!(
      tbl.update(&mut pool, &Value::Int(99), &row_at(0, Value::Int(99), "x", 0)),
      Err(TableError::KeyNotFound)
    ));

    let r1_same = row_at(0, Value::Int(1), "a2", 10);
    tbl.update(&mut pool, &Value::Int(1), &r1_same).unwrap();
    assert_eq!(tbl.get(&mut pool, &Value::Int(1)).unwrap(), Some(r1_same.clone()));

    let r1_moved = row_at(0, Value::Int(3), "a3", 30);
    tbl.update(&mut pool, &Value::Int(1), &r1_moved).unwrap();
    assert_eq!(tbl.get(&mut pool, &Value::Int(1)).unwrap(), None);
    assert_eq!(tbl.get(&mut pool, &Value::Int(3)).unwrap(), Some(r1_moved.clone()));

    let collide = row_at(0, Value::Int(2), "boom", 999);
    assert!(matches!(
      tbl.update(&mut pool, &Value::Int(3), &collide),
      Err(TableError::DuplicateKey)
    ));
    assert_eq!(tbl.get(&mut pool, &Value::Int(3)).unwrap(), Some(r1_moved));
    assert_eq!(tbl.get(&mut pool, &Value::Int(2)).unwrap(), Some(r2.clone()));

    assert!(tbl.delete(&mut pool, &Value::Int(2)).unwrap());
    assert!(!tbl.delete(&mut pool, &Value::Int(2)).unwrap());
    assert_eq!(tbl.get(&mut pool, &Value::Int(2)).unwrap(), None);
  }

  #[test]
  fn tables_are_independent_and_persist_across_reopen() {
    let db = TempDb::new();
    {
      let mut pool = db.open();
      create_table(&mut pool, "t1", schema_at(0, DataType::Int)).unwrap();
      create_table(&mut pool, "t2", schema_at(0, DataType::Int)).unwrap();

      let t1 = Table::open(&mut pool, "t1").unwrap();
      let t2 = Table::open(&mut pool, "t2").unwrap();

      t1.insert(&mut pool, &row_at(0, Value::Int(1), "from_t1", 100)).unwrap();
      t2.insert(&mut pool, &row_at(0, Value::Int(1), "from_t2", 200)).unwrap();
      t2.insert(&mut pool, &row_at(0, Value::Int(2), "only_t2", 201)).unwrap();
    }

    let mut pool = db.open();
    let t1 = Table::open(&mut pool, "t1").unwrap();
    let t2 = Table::open(&mut pool, "t2").unwrap();

    assert_eq!(t1.scan(&mut pool).unwrap(), vec![row_at(0, Value::Int(1), "from_t1", 100)]);
    assert_eq!(
      t2.scan(&mut pool).unwrap(),
      vec![
        row_at(0, Value::Int(1), "from_t2", 200),
        row_at(0, Value::Int(2), "only_t2", 201),
      ]
    );
  }

  #[test]
  fn root_splits_and_writeback_survive_reopen() {
    let db = TempDb::new();
    let payload = "x".repeat(150);
    const COUNT: i64 = 2000;

    {
      let mut pool = db.open();
      create_table(&mut pool, "large", schema_at(2, DataType::Int)).unwrap();
      let tbl = Table::open(&mut pool, "large").unwrap();
      for i in 0..COUNT {
        tbl.insert(&mut pool, &row_at(2, Value::Int(i), &payload, i as i64)).unwrap();
      }
    }

    let mut pool = db.open();
    let tbl = Table::open(&mut pool, "large").unwrap();
    let rows = tbl.scan(&mut pool).unwrap();
    assert_eq!(rows.len(), COUNT as usize);
    for (i, r) in rows.iter().enumerate() {
      assert_eq!(r[2], Value::Int(i as i64));
      assert_eq!(tbl.get(&mut pool, &Value::Int(i as i64)).unwrap().as_ref(), Some(r));
    }
  }

  #[test]
  fn outer_transaction_rollback_and_failed_insert_keeps_txn_open() {
    let db = TempDb::new();
    let mut pool = db.open();
    create_table(&mut pool, "tx_tbl", schema_at(0, DataType::Int)).unwrap();

    let tbl = Table::open(&mut pool, "tx_tbl").unwrap();
    for i in 0..20i64 {
      tbl.insert(&mut pool, &row_at(0, Value::Int(i), "init", i)).unwrap();
    }
    let baseline = tbl.scan(&mut pool).unwrap();

    pool.begin().unwrap();
    for i in 0..10i64 {
      assert!(tbl.delete(&mut pool, &Value::Int(i)).unwrap());
    }
    for i in 100..250i64 {
      tbl.insert(&mut pool, &row_at(0, Value::Int(i), "temp", i)).unwrap();
    }

    assert!(matches!(
      tbl.insert(&mut pool, &row_at(0, Value::Int(150), "dup", 150)),
      Err(TableError::DuplicateKey)
    ));
    assert!(pool.in_txn);

    pool.rollback().unwrap();
    assert!(!pool.in_txn);
    assert_eq!(tbl.scan(&mut pool).unwrap(), baseline);
  }

  #[test]
  fn drain_refill_and_reversed_range_returns_empty() {
    let db = TempDb::new();
    let mut pool = db.open();
    create_table(&mut pool, "t", schema_at(0, DataType::Int)).unwrap();

    let tbl = Table::open(&mut pool, "t").unwrap();
    for i in 0..100i64 {
      tbl.insert(&mut pool, &row_at(0, Value::Int(i), &"p".repeat(60), i)).unwrap();
    }
    for i in 0..100i64 {
      assert!(tbl.delete(&mut pool, &Value::Int(i)).unwrap());
    }
    assert!(tbl.scan(&mut pool).unwrap().is_empty());

    let after = row_at(0, Value::Int(42), "after", 42);
    tbl.insert(&mut pool, &after).unwrap();
    assert_eq!(tbl.scan(&mut pool).unwrap(), vec![after]);

    let empty = tbl
      .range(
        &mut pool,
        Bound::Included(&Value::Int(100)),
        Bound::Included(&Value::Int(10)),
      )
      .unwrap();
    assert!(empty.is_empty());
  }

  #[test]
  fn open_errors_drop_table_single_col_and_root_collapse() {
    let db = TempDb::new();
    let mut pool = db.open();

    assert!(matches!(
      Table::open(&mut pool, "missing"),
      Err(TableError::Catalog(CatalogError::TableNotFound { .. }))
    ));

    let pk_only = Schema::new(vec![Column::new("id".into(), DataType::Int, true)]).unwrap();
    create_table(&mut pool, "Ids", pk_only).unwrap();
    let ids = Table::open(&mut pool, "IDS").unwrap();
    ids.insert(&mut pool, &[Value::Int(7)]).unwrap();
    assert_eq!(ids.get(&mut pool, &Value::Int(7)).unwrap(), Some(vec![Value::Int(7)]));
    assert_eq!(ids.scan(&mut pool).unwrap(), vec![vec![Value::Int(7)]]);

    crate::tables::catalog::drop_table(&mut pool, "ids").unwrap();
    assert!(matches!(
      ids.get(&mut pool, &Value::Int(7)),
      Err(TableError::Catalog(CatalogError::TableNotFound { .. }))
    ));
    assert!(matches!(
      ids.insert(&mut pool, &[Value::Int(8)]),
      Err(TableError::Catalog(CatalogError::TableNotFound { .. }))
    ));

    create_table(&mut pool, "shrink", schema_at(0, DataType::Int)).unwrap();
    let tbl = Table::open(&mut pool, "shrink").unwrap();
    let initial_root = tbl.root(&mut pool).unwrap();

    for i in 0..200i64 {
      tbl.insert(&mut pool, &row_at(0, Value::Int(i), &"z".repeat(120), i)).unwrap();
    }
    let peak_root = tbl.root(&mut pool).unwrap();
    assert_ne!(peak_root, initial_root);

    for i in 0..200i64 {
      assert!(tbl.delete(&mut pool, &Value::Int(i)).unwrap());
    }
    let collapsed_root = tbl.root(&mut pool).unwrap();
    assert_ne!(collapsed_root, peak_root);

    assert_eq!(TableError::DuplicateKey.to_string(), "duplicate primary key");
    assert_eq!(TableError::KeyNotFound.to_string(), "primary key not found");
    assert!(TableError::DuplicateKey.source().is_none());
    assert!(TableError::from(ValueError::NullPrimaryKey).source().is_some());
  }
}
