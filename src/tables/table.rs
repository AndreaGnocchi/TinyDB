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

fn encode_bounds(
  start: Bound<&Value>,
  end: Bound<&Value>,
  pk_ty: crate::tables::value::DataType,
) -> Result<(Bound<Vec<u8>>, Bound<Vec<u8>>)> {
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
