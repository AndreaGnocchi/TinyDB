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

pub(crate) fn with_txn<T, F>(pool: &mut BufferPool, f: F) -> Result<T>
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

#[cfg(test)]
mod tests {
  use std::{collections::HashSet, error::Error, path::PathBuf, sync::atomic::{AtomicU64, Ordering}};

  use super::*;
  use crate::{
    storage::paging::pager::{Pager, PagerError}, tables::{schema::Column, value::DataType},
  };

  struct TempDb(PathBuf);

  impl TempDb {
    fn new() -> Self {
      static NEXT: AtomicU64 = AtomicU64::new(0);
      let n = NEXT.fetch_add(1, Ordering::Relaxed);
      let path = std::env::temp_dir().join(format!("catalog-test-{}-{n}.db", std::process::id()));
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
    }
  }

  fn close(pool: BufferPool) {
    drop(pool);
  }

  fn fresh() -> (TempDb, BufferPool) {
    let db = TempDb::new();
    let pool = db.open();
    (db, pool)
  }

  fn schema() -> Schema {
    Schema::new(vec![
      Column::new("id".into(), DataType::Int, true),
      Column::new("name".into(), DataType::Text, false),
    ])
      .unwrap()
  }

  fn largest_schema() -> Schema {
    let mut remaining = MAX_VALUE_LEN - ROOT_PAGE_LEN - 2;
    let mut columns = vec![];
    while remaining > 0 {
      let cost = match remaining {
        r if r <= 68 => r,
        r if r - 68 >= 5 => 68,
        r => r - 5,
      };
      let name = format!("{}{}", (b'a' + columns.len() as u8) as char, "x".repeat(cost - 5));
      columns.push(Column::new(name, DataType::Int, columns.is_empty()));
      remaining -= cost;
    }
    Schema::new(columns).unwrap()
  }

  fn page_count(pool: &BufferPool) -> u64 {
    pool.header().page_count
  }

  fn catalog_root(pool: &BufferPool) -> u64 {
    pool.header().catalog_root
  }

  fn names(entries: &[TableEntry]) -> Vec<&str> {
    entries.iter().map(|e| e.name.as_str()).collect()
  }

  fn inject(pool: &mut BufferPool, key: &[u8], value: &[u8]) {
    pool.begin().unwrap();
    let mut catalog = BTree::open_or_create_catalog(pool).unwrap();
    catalog.insert(pool, key, value).unwrap();
    pool.commit().unwrap();
  }

  fn raw_row(pool: &mut BufferPool, key: &[u8]) -> Option<Vec<u8>> {
    BTree::open(catalog_root(pool)).get(pool, key).unwrap()
  }

  fn valid_value(root: u64) -> Vec<u8> {
    TableEntry { name: "x".into(), schema: schema(), root }.encode().unwrap()
  }

  fn is_corrupt(e: CatalogError, want: &str) -> bool {
    matches!(e, CatalogError::CorruptEntry(r) if r == want)
  }

  #[test]
  fn normalize_lowercases_ascii_only() {
    assert_eq!(normalize_table_name("Users").unwrap(), "users");
    assert_eq!(normalize_table_name("ÀB_c1").unwrap(), "Àb_c1");
    assert_eq!(normalize_table_name("with space").unwrap(), "with space");
  }

  #[test]
  fn normalize_enforces_length_in_bytes() {
    assert!(normalize_table_name(&"a".repeat(MAX_NAME_LEN)).is_ok());
    assert!(normalize_table_name(&"é".repeat(MAX_NAME_LEN / 2)).is_ok());

    let CatalogError::InvalidTableName { reason } = normalize_table_name("").unwrap_err() else { panic!() };
    assert!(reason.contains("empty"));
    let too_long = "é".repeat(MAX_NAME_LEN / 2 + 1);
    let CatalogError::InvalidTableName { reason } = normalize_table_name(&too_long).unwrap_err() else { panic!() };
    assert!(reason.contains(&format!("{} bytes", too_long.len())));
  }

  #[test]
  fn invalid_names_are_rejected_by_every_function_without_side_effects() {
    let (_db, mut pool) = fresh();
    let pages = page_count(&pool);

    for bad in ["".to_string(), "a".repeat(MAX_NAME_LEN + 1)] {
      let invalid = |e: CatalogError| matches!(e, CatalogError::InvalidTableName { .. });
      assert!(invalid(create_table(&mut pool, &bad, schema()).unwrap_err()));
      assert!(invalid(get_table(&mut pool, &bad).unwrap_err()));
      assert!(invalid(update_root(&mut pool, &bad, 5).unwrap_err()));
      assert!(invalid(drop_table(&mut pool, &bad).unwrap_err()));
    }

    assert_eq!(catalog_root(&pool), NO_PAGE);
    assert_eq!(page_count(&pool), pages);
    assert!(!pool.in_txn);
  }

  #[test]
  fn create_get_and_list() {
    let (_db, mut pool) = fresh();
    let entry = create_table(&mut pool, "Users", schema()).unwrap();

    assert_eq!(entry.name, "users");
    assert_eq!(entry.schema, schema());
    assert_ne!(entry.root, NO_PAGE);
    assert!(!pool.in_txn, "create_table must close the transaction it opened");

    assert_eq!(get_table(&mut pool, "users").unwrap(), Some(entry.clone()));
    assert_eq!(get_table(&mut pool, "missing").unwrap(), None);
    assert_eq!(list_tables(&mut pool).unwrap(), vec![entry]);
  }

  #[test]
  fn lookup_is_case_insensitive() {
    let (_db, mut pool) = fresh();
    let entry = create_table(&mut pool, "MiXeD", schema()).unwrap();
    for name in ["mixed", "MIXED", "Mixed", "mIxEd"] {
      assert_eq!(get_table(&mut pool, name).unwrap(), Some(entry.clone()), "{name}");
    }
  }

  #[test]
  fn empty_database_has_no_tables_and_reads_do_not_allocate() {
    let (_db, mut pool) = fresh();
    assert_eq!(get_table(&mut pool, "t").unwrap(), None);
    assert!(list_tables(&mut pool).unwrap().is_empty());
    assert_eq!(catalog_root(&pool), NO_PAGE);
    assert_eq!(page_count(&pool), 1);
  }

  #[test]
  fn list_is_sorted_by_name_whatever_the_creation_order() {
    let (_db, mut pool) = fresh();
    for name in ["pear", "Apple", "fig", "banana"] {
      create_table(&mut pool, name, schema()).unwrap();
    }
    assert_eq!(names(&list_tables(&mut pool).unwrap()), ["apple", "banana", "fig", "pear"]);
  }

  #[test]
  fn each_table_gets_its_own_root_and_its_own_tree() {
    let (_db, mut pool) = fresh();
    let a = create_table(&mut pool, "a", schema()).unwrap();
    let b = create_table(&mut pool, "b", schema()).unwrap();
    assert_ne!(a.root, b.root);

    for root in [a.root, b.root] {
      assert!(BTree::open(root).scan_all(&mut pool).unwrap().is_empty());
    }

    let mut ta = BTree::open(a.root);
    ta.insert(&mut pool, b"k", b"in a").unwrap();
    let mut tb = BTree::open(b.root);
    tb.insert(&mut pool, b"k", b"in b").unwrap();

    assert_eq!(ta.get(&mut pool, b"k").unwrap(), Some(b"in a".to_vec()));
    assert_eq!(tb.get(&mut pool, b"k").unwrap(), Some(b"in b".to_vec()));
    assert_eq!(list_tables(&mut pool).unwrap().len(), 2);
  }

  #[test]
  fn largest_possible_entry_round_trips() {
    let (db, mut pool) = fresh();
    let name = "n".repeat(MAX_NAME_LEN);
    let entry = create_table(&mut pool, &name, largest_schema()).unwrap();
    assert_eq!(entry.encode().unwrap().len(), MAX_VALUE_LEN);

    close(pool);
    let mut pool = db.open();
    assert_eq!(get_table(&mut pool, &name).unwrap(), Some(entry));
  }

  #[test]
  fn duplicate_names_are_rejected_including_case_variants() {
    let (_db, mut pool) = fresh();
    let original = create_table(&mut pool, "users", schema()).unwrap();
    let pages = page_count(&pool);

    let other = Schema::new(vec![Column::new("k".into(), DataType::Text, true)]).unwrap();
    for attempt in ["users", "USERS", "Users"] {
      match create_table(&mut pool, attempt, other.clone()).unwrap_err() {
        CatalogError::TableExists { name } => assert_eq!(name, "users", "{attempt}"),
        e => panic!("expected TableExists, got {e:?}"),
      }
    }

    assert!(!pool.in_txn);
    assert_eq!(page_count(&pool), pages, "a rejected create must not leak pages");
    assert_eq!(list_tables(&mut pool).unwrap(), vec![original]);
  }

  #[test]
  fn rolled_back_create_leaves_nothing_behind() {
    let (_db, mut pool) = fresh();
    let pages = page_count(&pool);

    pool.begin().unwrap();
    create_table(&mut pool, "ghost", schema()).unwrap();
    assert!(pool.in_txn, "create_table must join the caller's transaction, not end it");
    pool.rollback().unwrap();

    assert_eq!(get_table(&mut pool, "ghost").unwrap(), None);
    assert!(list_tables(&mut pool).unwrap().is_empty());
    assert_eq!(catalog_root(&pool), NO_PAGE);
    assert_eq!(page_count(&pool), pages);
    assert!(!pool.in_txn);
  }

  #[test]
  fn rollback_keeps_earlier_committed_tables() {
    let (_db, mut pool) = fresh();
    let keep = create_table(&mut pool, "keep", schema()).unwrap();
    let pages = page_count(&pool);
    let root = catalog_root(&pool);

    pool.begin().unwrap();
    create_table(&mut pool, "gone1", schema()).unwrap();
    create_table(&mut pool, "gone2", schema()).unwrap();
    drop_table(&mut pool, "keep").unwrap();
    pool.rollback().unwrap();

    assert_eq!(list_tables(&mut pool).unwrap(), vec![keep]);
    assert_eq!((page_count(&pool), catalog_root(&pool)), (pages, root));
  }

  #[test]
  fn failed_call_in_an_outer_transaction_does_not_end_it() {
    let (_db, mut pool) = fresh();
    pool.begin().unwrap();
    create_table(&mut pool, "a", schema()).unwrap();
    assert!(matches!(create_table(&mut pool, "A", schema()), Err(CatalogError::TableExists { .. })));
    assert!(pool.in_txn);
    create_table(&mut pool, "b", schema()).unwrap();
    pool.commit().unwrap();

    assert_eq!(names(&list_tables(&mut pool).unwrap()), ["a", "b"]);
  }

  #[test]
  fn failing_on_an_empty_database_does_not_create_a_catalog() {
    let (_db, mut pool) = fresh();
    assert!(matches!(update_root(&mut pool, "nope", 2), Err(CatalogError::TableNotFound { .. })));
    assert!(matches!(drop_table(&mut pool, "nope"), Err(CatalogError::TableNotFound { .. })));
    assert_eq!(catalog_root(&pool), NO_PAGE);
    assert_eq!(page_count(&pool), 1);
    assert!(!pool.in_txn);
  }

  #[test]
  fn tables_survive_reopening() {
    let (db, mut pool) = fresh();
    let a = create_table(&mut pool, "alpha", schema()).unwrap();
    let b = create_table(&mut pool, "Beta", largest_schema()).unwrap();
    let root = catalog_root(&pool);
    close(pool);

    let mut pool = db.open();
    assert_eq!(catalog_root(&pool), root);
    assert_eq!(list_tables(&mut pool).unwrap(), vec![a.clone(), b.clone()]);
    assert_eq!(get_table(&mut pool, "BETA").unwrap(), Some(b));
    assert_eq!(create_table(&mut pool, "alpha", schema()).unwrap_err().to_string(), "table already exists: 'alpha'");
  }

  #[test]
  fn separately_committed_creates_all_persist() {
    let (db, mut pool) = fresh();
    for i in 0..40 {
      create_table(&mut pool, &format!("t{i:02}"), schema()).unwrap();
      assert!(!pool.in_txn);
    }
    close(pool);

    let mut pool = db.open();
    assert_eq!(list_tables(&mut pool).unwrap().len(), 40);
  }

  #[test]
  fn many_tables_split_the_catalog_and_stay_findable() {
    let (db, mut pool) = fresh();
    const N: usize = 1000;

    pool.begin().unwrap();
    for i in 0..N {
      create_table(&mut pool, &format!("Table_{:04}", (i * 7919) % N), schema()).unwrap();
    }
    pool.commit().unwrap();

    let stats = BTree::open(catalog_root(&pool)).check(&mut pool).unwrap();
    assert!(stats.depth >= 2, "catalog should have split, depth {}", stats.depth);
    assert_eq!(stats.entries, N as u64);

    let all = list_tables(&mut pool).unwrap();
    assert_eq!(all.len(), N);
    assert!(all.windows(2).all(|w| w[0].name < w[1].name));
    assert_eq!(all.iter().map(|e| e.root).collect::<HashSet<_>>().len(), N, "roots must be distinct");

    for i in 0..N {
      let e = get_table(&mut pool, &format!("TABLE_{i:04}")).unwrap().expect("table missing");
      assert_eq!(e.name, format!("table_{i:04}"));
    }

    pool.begin().unwrap();
    for i in (0..N).step_by(2) {
      drop_table(&mut pool, &format!("table_{i:04}")).unwrap();
    }
    pool.commit().unwrap();

    assert_eq!(BTree::open(catalog_root(&pool)).check(&mut pool).unwrap().entries, (N / 2) as u64);
    close(pool);

    let mut pool = db.open();
    let rest = list_tables(&mut pool).unwrap();
    assert_eq!(rest.len(), N / 2);
    assert!(rest.iter().all(|e| e.name[6..].parse::<usize>().unwrap() % 2 == 1));
  }

  #[test]
  fn update_root_changes_only_the_root_and_persists() {
    let (db, mut pool) = fresh();
    let a = create_table(&mut pool, "a", schema()).unwrap();
    let b = create_table(&mut pool, "b", largest_schema()).unwrap();

    pool.begin().unwrap();
    let new_root = BTree::create(&mut pool).unwrap().root();
    pool.commit().unwrap();

    update_root(&mut pool, "B", new_root).unwrap();
    assert!(!pool.in_txn);

    let expected_b = TableEntry { root: new_root, ..b };
    assert_eq!(get_table(&mut pool, "b").unwrap(), Some(expected_b.clone()));
    assert_eq!(get_table(&mut pool, "a").unwrap(), Some(a.clone()));
    close(pool);

    let mut pool = db.open();
    assert_eq!(list_tables(&mut pool).unwrap(), vec![a, expected_b]);
  }

  #[test]
  fn update_root_errors() {
    let (_db, mut pool) = fresh();
    let entry = create_table(&mut pool, "t", schema()).unwrap();

    match update_root(&mut pool, "Missing", 3).unwrap_err() {
      CatalogError::TableNotFound { name } => assert_eq!(name, "missing"),
      e => panic!("{e:?}"),
    }
    assert!(is_corrupt(update_root(&mut pool, "t", NO_PAGE).unwrap_err(), "new_root cannot be NO_PAGE"));
    assert!(is_corrupt(update_root(&mut pool, "missing", NO_PAGE).unwrap_err(), "new_root cannot be NO_PAGE"));

    assert_eq!(get_table(&mut pool, "t").unwrap(), Some(entry));
    assert!(!pool.in_txn);
  }

  #[test]
  fn drop_removes_the_table_and_allows_recreation() {
    let (db, mut pool) = fresh();
    create_table(&mut pool, "keep", schema()).unwrap();
    create_table(&mut pool, "temp", schema()).unwrap();

    drop_table(&mut pool, "TEMP").unwrap();
    assert_eq!(get_table(&mut pool, "temp").unwrap(), None);
    assert_eq!(names(&list_tables(&mut pool).unwrap()), ["keep"]);
    match drop_table(&mut pool, "temp").unwrap_err() {
      CatalogError::TableNotFound { name } => assert_eq!(name, "temp"),
      e => panic!("{e:?}"),
    }

    let again = Schema::new(vec![Column::new("k".into(), DataType::Text, true)]).unwrap();
    let fresh_entry = create_table(&mut pool, "temp", again.clone()).unwrap();
    assert_eq!(fresh_entry.schema, again);
    close(pool);

    let mut pool = db.open();
    assert_eq!(get_table(&mut pool, "temp").unwrap(), Some(fresh_entry));
  }

  #[test]
  fn entry_encoding_round_trips() {
    let entry = TableEntry { name: "t".into(), schema: largest_schema(), root: 0x0102_0304_0506_0708 };
    let bytes = entry.encode().unwrap();
    assert_eq!(&bytes[..8], &0x0102_0304_0506_0708u64.to_le_bytes());
    assert_eq!(&bytes[8..], &entry.schema.encode().unwrap()[..]);
    assert_eq!(TableEntry::decode(b"t", &bytes).unwrap(), entry);
  }

  #[test]
  fn decode_rejects_bad_keys() {
    let value = valid_value(5);
    let reason = "invalid catalog key length";
    assert!(is_corrupt(TableEntry::decode(b"", &value).unwrap_err(), reason));
    assert!(is_corrupt(TableEntry::decode(&[b'a'; MAX_NAME_LEN + 1], &value).unwrap_err(), reason));
    assert!(is_corrupt(TableEntry::decode(&[0xFF, 0xFE], &value).unwrap_err(), "invalid UTF-8 in catalog key"));
  }

  #[test]
  fn decode_rejects_bad_values() {
    let good = valid_value(5);

    assert!(is_corrupt(
      TableEntry::decode(b"t", &vec![0; MAX_VALUE_LEN + 1]).unwrap_err(),
      "catalog value exceeds MAX_VALUE_LEN"
    ));
    for len in 0..ROOT_PAGE_LEN {
      assert!(is_corrupt(TableEntry::decode(b"t", &good[..len]).unwrap_err(), "catalog value truncated before root page"));
    }
    let zero_root = [vec![0u8; ROOT_PAGE_LEN], schema().encode().unwrap()].concat();
    assert!(is_corrupt(TableEntry::decode(b"t", &zero_root).unwrap_err(), "table root is NO_PAGE"));

    let mut bad_schema = 5u64.to_le_bytes().to_vec();
    bad_schema.extend([1, 0, 9, 9]);
    assert!(matches!(
      TableEntry::decode(b"t", &bad_schema).unwrap_err(),
      CatalogError::Schema(SchemaError::CorruptEncoding(_))
    ));
  }

  #[test]
  fn every_truncation_of_a_valid_value_is_an_error_not_a_panic() {
    let good = valid_value(5);
    for len in 0..good.len() {
      assert!(TableEntry::decode(b"t", &good[..len]).is_err(), "len {len}");
    }
    assert!(TableEntry::decode(b"t", &good).is_ok());
  }

  #[test]
  fn corrupt_rows_surface_as_errors_through_the_api() {
    let (_db, mut pool) = fresh();
    let good = create_table(&mut pool, "good", schema()).unwrap();

    let zero_root = [vec![0u8; 8], schema().encode().unwrap()].concat();
    let bad_schema = [5u64.to_le_bytes().to_vec(), vec![1, 0, 9, 9]].concat();
    inject(&mut pool, b"short", &[1, 2, 3]);
    inject(&mut pool, b"zeroroot", &zero_root);
    inject(&mut pool, b"badschema", &bad_schema);

    assert!(is_corrupt(get_table(&mut pool, "short").unwrap_err(), "catalog value truncated before root page"));
    assert!(is_corrupt(get_table(&mut pool, "zeroroot").unwrap_err(), "table root is NO_PAGE"));
    assert!(matches!(get_table(&mut pool, "badschema").unwrap_err(), CatalogError::Schema(_)));

    assert_eq!(get_table(&mut pool, "good").unwrap(), Some(good));
    assert!(list_tables(&mut pool).is_err());

    let before = raw_row(&mut pool, b"badschema");
    assert!(matches!(update_root(&mut pool, "badschema", 9), Err(CatalogError::Schema(_))));
    assert_eq!(raw_row(&mut pool, b"badschema"), before);
    assert!(!pool.in_txn);

    for name in ["short", "zeroroot", "badschema"] {
      drop_table(&mut pool, name).unwrap();
    }
    assert_eq!(names(&list_tables(&mut pool).unwrap()), ["good"]);
  }

  #[test]
  fn list_reports_bad_keys_in_the_catalog() {
    for bad_key in [vec![b'k'; MAX_NAME_LEN + 1], vec![0xFF, 0xFE]] {
      let (_db, mut pool) = fresh();
      inject(&mut pool, &bad_key, &valid_value(5));
      assert!(matches!(list_tables(&mut pool), Err(CatalogError::CorruptEntry(_))));
    }
  }

  #[test]
  fn pager_errors_inside_the_pool_become_btree_errors() {
    let e = CatalogError::from(PoolError::Pager(PagerError::CorruptHeader));
    assert!(matches!(e, CatalogError::BTree(BTreeError::Pager(PagerError::CorruptHeader))));
  }

  #[test]
  fn errors_display_and_expose_their_source() {
    assert_eq!(CatalogError::TableNotFound { name: "t".into() }.to_string(), "table not found: 't'");
    assert_eq!(
      CatalogError::InvalidTableName { reason: "x".into() }.to_string(),
      "invalid table name: x"
    );
    assert_eq!(CatalogError::CorruptEntry("boom").to_string(), "corrupt catalog entry: boom");

    let wrapped = CatalogError::from(SchemaError::EmptyColumns);
    assert!(wrapped.to_string().starts_with("schema error: "));
    assert!(wrapped.source().is_some());
    assert!(CatalogError::CorruptEntry("x").source().is_none());
    assert!(CatalogError::TableExists { name: "t".into() }.source().is_none());
  }
}
