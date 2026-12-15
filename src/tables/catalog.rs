use std::{error::Error, fmt};

use crate::{storage::{btree::{BTree, BTreeError, MAX_VALUE_LEN}, paging::{buffer_pool::{BufferPool, PoolError}, pager::NO_PAGE}}, tables::schema::{MAX_NAME_LEN, ROOT_PAGE_LEN, Schema, SchemaError}};

#[derive(Debug)]
pub enum CatalogError {
  TableExists { name: String },
  TableNotFound { name: String },
  InvalidTableName { reason: String },
  CorruptEntry(&'static str),
  Schema(SchemaError),
  BTree(BTreeError),
  Pool(PoolError),
}

pub type Result<T> = std::result::Result<T, CatalogError>;

impl fmt::Display for CatalogError {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    match self {
      CatalogError::TableExists { name } => write!(f, "table already exists: '{name}'"),
      CatalogError::TableNotFound { name } => write!(f, "table not found: '{name}'"),
      CatalogError::InvalidTableName { reason } => write!(f, "invalid table name: {reason}"),
      CatalogError::CorruptEntry(reason) => write!(f, "corrupt catalog entry: {reason}"),
      CatalogError::Schema(e) => write!(f, "schema error: {e}"),
      CatalogError::BTree(e) => write!(f, "btree error: {e}"),
      CatalogError::Pool(e) => write!(f, "buffer pool error: {e}"),
    }
  }
}

impl Error for CatalogError {
  fn source(&self) -> Option<&(dyn Error + 'static)> {
    match self {
      CatalogError::Schema(e) => Some(e),
      CatalogError::BTree(e) => Some(e),
      CatalogError::Pool(e) => Some(e),
      _ => None,
    }
  }
}

impl From<SchemaError> for CatalogError {
  fn from(e: SchemaError) -> Self {
    Self::Schema(e)
  }
}

impl From<BTreeError> for CatalogError {
  fn from(e: BTreeError) -> Self {
    Self::BTree(e)
  }
}

impl From<PoolError> for CatalogError {
  fn from(e: PoolError) -> Self {
    match e {
      PoolError::Pager(pager_err) => Self::BTree(BTreeError::Pager(pager_err)),
      other => Self::Pool(other),
    }
  }
}

pub fn normalize_table_name(name: &str) -> Result<String> {
  if name.is_empty() {
    return Err(CatalogError::InvalidTableName {
      reason: "table name cannot be empty".to_owned(),
    });
  }
  if name.len() > MAX_NAME_LEN {
    return Err(CatalogError::InvalidTableName {
      reason: format!(
        "table name length of {} bytes exceeds maximum of {MAX_NAME_LEN}",
        name.len()
      ),
    });
  }
  
  Ok(name.to_ascii_lowercase())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TableEntry {
  pub name: String,
  pub schema: Schema,
  pub root: u64,
}

impl TableEntry {
  pub fn encode(&self) -> Result<Vec<u8>> {
    debug_assert_ne!(self.root, NO_PAGE, "table root cannot be NO_PAGE");

    let schema_bytes = self.schema.encode()?;
    let total_len = ROOT_PAGE_LEN + schema_bytes.len();
    debug_assert!(
      total_len <= MAX_VALUE_LEN,
      "encoded catalog entry ({total_len} bytes) exceeds MAX_VALUE_LEN ({MAX_VALUE_LEN})"
    );

    let mut buf = Vec::with_capacity(total_len);
    buf.extend_from_slice(&self.root.to_le_bytes());
    buf.extend_from_slice(&schema_bytes);
    
    Ok(buf)
  }

  pub fn decode(key: &[u8], value: &[u8]) -> Result<Self> {
    if key.is_empty() || key.len() > MAX_NAME_LEN {
      return Err(CatalogError::CorruptEntry("invalid catalog key length"));
    }
    let name = std::str::from_utf8(key)
      .map_err(|_| CatalogError::CorruptEntry("invalid UTF-8 in catalog key"))?
      .to_owned();

    if value.len() > MAX_VALUE_LEN {
      return Err(CatalogError::CorruptEntry(
        "catalog value exceeds MAX_VALUE_LEN",
      ));
    }
    if value.len() < ROOT_PAGE_LEN {
      return Err(CatalogError::CorruptEntry(
        "catalog value truncated before root page",
      ));
    }

    let root_bytes: [u8; ROOT_PAGE_LEN] = value[..ROOT_PAGE_LEN]
      .try_into()
      .map_err(|_| CatalogError::CorruptEntry("invalid root page slice"))?;
    let root = u64::from_le_bytes(root_bytes);
    if root == NO_PAGE {
      return Err(CatalogError::CorruptEntry("table root is NO_PAGE"));
    }

    let schema = Schema::decode(&value[ROOT_PAGE_LEN..])?;
    
    Ok(Self {
      name,
      schema,
      root,
    })
  }
}

fn with_txn<T, F>(pool: &mut BufferPool, f: F) -> Result<T>
where
  F: FnOnce(&mut BufferPool) -> Result<T> {
  let owned_txn = if !pool.in_txn {
    pool.begin()?;
    true
  } else {
    false
  };

  match f(pool) {
    Ok(val) => {
      if owned_txn && let Err(e) = pool.commit() {
        let _ = pool.rollback();
        return Err(e.into());
      }
      Ok(val)
    }
    Err(e) => {
      if owned_txn {
        let _ = pool.rollback();
      }
      Err(e)
    }
  }
}

pub fn create_table(
  pool: &mut BufferPool,
  name: &str,
  schema: Schema,
) -> Result<TableEntry> {
  let canonical_name = normalize_table_name(name)?;

  with_txn(pool, |pool| {
    let key = canonical_name.as_bytes();
    let mut catalog = BTree::open_or_create_catalog(pool)?;
    if catalog.get(pool, key)?.is_some() {
      return Err(CatalogError::TableExists {
        name: canonical_name,
      });
    }

    let table_tree = BTree::create(pool)?;
    let entry = TableEntry {
      name: canonical_name,
      schema,
      root: table_tree.root(),
    };
    let encoded = entry.encode()?;
    catalog.insert(pool, entry.name.as_bytes(), &encoded)?;
    Ok(entry)
  })
}

pub fn get_table(pool: &mut BufferPool, name: &str) -> Result<Option<TableEntry>> {
  let canonical_name = normalize_table_name(name)?;
  let catalog_root = pool.header().catalog_root;
  if catalog_root == NO_PAGE {
    return Ok(None);
  }

  let key = canonical_name.as_bytes();
  let catalog = BTree::open(catalog_root);
  match catalog.get(pool, key)? {
    Some(raw) => Ok(Some(TableEntry::decode(key, &raw)?)),
    None => Ok(None),
  }
}

pub fn list_tables(pool: &mut BufferPool) -> Result<Vec<TableEntry>> {
  let catalog_root = pool.header().catalog_root;
  if catalog_root == NO_PAGE {
    return Ok(Vec::new());
  }

  let catalog = BTree::open(catalog_root);
  let rows = catalog.scan_all(pool)?;
  let mut entries = Vec::with_capacity(rows.len());
  for (key, raw) in rows {
    entries.push(TableEntry::decode(&key, &raw)?);
  }
  
  Ok(entries)
}

pub fn update_root(pool: &mut BufferPool, name: &str, new_root: u64) -> Result<()> {
  if new_root == NO_PAGE {
    return Err(CatalogError::CorruptEntry("new_root cannot be NO_PAGE"));
  }
  let canonical_name = normalize_table_name(name)?;

  with_txn(pool, |pool| {
    let key = canonical_name.as_bytes();
    let mut catalog = BTree::open_or_create_catalog(pool)?;
    let Some(raw) = catalog.get(pool, key)? else {
      return Err(CatalogError::TableNotFound {
        name: canonical_name,
      });
    };

    let mut entry = TableEntry::decode(key, &raw)?;
    entry.root = new_root;
    let encoded = entry.encode()?;
    catalog.insert(pool, key, &encoded)?;
    Ok(())
  })
}

pub fn drop_table(pool: &mut BufferPool, name: &str) -> Result<()> {
  let canonical_name = normalize_table_name(name)?;

  with_txn(pool, |pool| {
    let key = canonical_name.as_bytes();
    let mut catalog = BTree::open_or_create_catalog(pool)?;
    if catalog.delete(pool, key)?.is_none() {
      return Err(CatalogError::TableNotFound {
        name: canonical_name,
      });
    }

    // pages are reclaimed once BTree can free a whole tree
    Ok(())
  })
}
