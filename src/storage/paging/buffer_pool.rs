use std::{collections::HashMap, error::Error, fmt};

use crate::storage::paging::pager::{DbHeader, NO_PAGE, PAGE_SIZE_USIZE, Pager, PagerError};

#[derive(Debug)]
pub enum PoolError {
  Pager(PagerError),
  PoolExhausted,
  PagePinned { page_id: u64 },
  NotResident { page_id: u64 },
  NotPinned { page_id: u64 },
  TransactionActive
}

pub type Result<T> = std::result::Result<T, PoolError>;

impl fmt::Display for PoolError {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    match self {
      PoolError::Pager(e) => write!(f, "pager error: {e}"),
      PoolError::PoolExhausted => write!(f, "buffer pool exhausted: all frames are pinned"),
      PoolError::PagePinned { page_id } => write!(f, "page {page_id} is currently pinned"),
      PoolError::NotResident { page_id } => write!(f, "page {page_id} is not in buffer pool"),
      PoolError::NotPinned { page_id } => write!(f, "page {page_id} is not pinned"),
      PoolError::TransactionActive => write!(f, "a transaction is already active"),
    }
  }
}

impl Error for PoolError {
  fn source(&self) -> Option<&(dyn Error + 'static)> {
    match self {
      PoolError::Pager(e) => Some(e),
      _ => None,
    }
  }
}

impl From<PagerError> for PoolError {
  fn from(e: PagerError) -> Self {
    Self::Pager(e)
  }
}

#[derive(Clone)]
pub struct Frame {
  pub page_id: u64,
  pub data: [u8; PAGE_SIZE_USIZE],
  pub pin_count: u32,
  pub dirty: bool,
  pub referenced: bool,
}

impl Default for Frame {
  fn default() -> Self {
    Self {
      page_id: NO_PAGE,
      data: [0u8; PAGE_SIZE_USIZE],
      pin_count: 0,
      dirty: false,
      referenced: false,
    }
  }
}

pub struct BufferPool {
  pub pager: Pager,
  pub frames: Vec<Frame>,
  pub page_table: HashMap<u64, usize>,
  pub free_list: Vec<usize>,
  pub clock_hand: usize,
  pub in_txn: bool,
}

impl Drop for BufferPool {
  fn drop(&mut self) {
    let _ = self.pager.close();
  }
}

impl BufferPool {
  pub fn new(pager: Pager, capacity: usize) -> Self {
    assert!(capacity > 0);

    let frames: Vec<Frame> = vec![Frame::default(); capacity];
    let free_list = (0..capacity).rev().collect();

    Self {
      pager,
      frames,
      page_table: HashMap::with_capacity(capacity),
      free_list,
      clock_hand: 0,
      in_txn: false,
    }
  }

  pub fn in_transaction(&self) -> bool {
    self.in_txn
  }
  
  fn check_page_id(&self, page_id: u64) -> Result<()> {
    if page_id == NO_PAGE {
      return Err(PoolError::Pager(PagerError::ReservedPageZero));
    }
    if page_id >= self.pager.num_pages() {
      return Err(PoolError::Pager(PagerError::PageOutOfBounds {
        page_id,
        page_count: self.pager.num_pages(),
      }));
    }

    Ok(())
  }

  fn flush_frame(&mut self, frame_idx: usize) -> Result<()> {
    let f = &mut self.frames[frame_idx];
    if f.dirty {
      self.pager.write_page(f.page_id, &f.data)?;
      f.dirty = false;
    }

    Ok(())
  }

  fn claim_frame(&mut self) -> Result<usize> {
    if let Some(frame_idx) = self.free_list.pop() {
      return Ok(frame_idx);
    }

    for _ in 0..(2 * self.frames.len()) {
      let i = self.clock_hand;
      self.clock_hand = (self.clock_hand + 1) % self.frames.len();

      let page_id = {
        let f = &mut self.frames[i];
        if f.pin_count > 0 {
          continue;
        }
        if f.referenced {
          f.referenced = false;
          continue;
        }
        f.page_id
      };

      self.flush_frame(i)?;
      self.page_table.remove(&page_id);
      self.frames[i].page_id = NO_PAGE;
      return Ok(i);
    }

    Err(PoolError::PoolExhausted)
  }

  fn release_frame(&mut self, frame_idx: usize) {
    let f = &mut self.frames[frame_idx];
    f.page_id = NO_PAGE;
    f.pin_count = 0;
    f.dirty = false;
    f.referenced = false;
    self.free_list.push(frame_idx);
  }

  fn install_frame(&mut self, frame_idx: usize, page_id: u64) {
    let f = &mut self.frames[frame_idx];
    f.page_id = page_id;
    f.pin_count = 1;
    f.dirty = false;
    f.referenced = true;
    self.page_table.insert(page_id, frame_idx);
  }

  pub fn fetch_page(&mut self, page_id: u64) -> Result<usize> {
    if self.page_table.contains_key(&page_id) {
      let i = self.page_table[&page_id];
      self.frames[i].pin_count += 1;
      self.frames[i].referenced = true;

      return Ok(i);
    }

    self.check_page_id(page_id)?;
    let i = self.claim_frame()?;
    if let Err(e) = self.pager.read_page(page_id, &mut self.frames[i].data) {
      self.release_frame(i);
      return Err(PoolError::Pager(e));
    }

    self.install_frame(i, page_id);
    Ok(i)
  }

  pub fn unpin_page(&mut self, page_id: u64, is_dirty: bool) -> Result<()> {
    if !self.page_table.contains_key(&page_id) {
      return Err(PoolError::NotResident { page_id });
    }

    let f = &mut self.frames[self.page_table[&page_id]];
    if f.pin_count == 0 {
      return Err(PoolError::NotPinned { page_id });
    }
    f.pin_count -= 1;
    f.dirty = f.dirty || is_dirty;

    Ok(())
  }

  pub fn read_page(&mut self, page_id: u64, out: &mut [u8; PAGE_SIZE_USIZE]) -> Result<()> {
    let i = self.fetch_page(page_id)?;
    out.copy_from_slice(&self.frames[i].data);

    self.unpin_page(page_id, false)
  }

  pub fn write_page(&mut self, page_id: u64, src: &[u8; PAGE_SIZE_USIZE]) -> Result<()> {
    self.check_page_id(page_id)?;

    let i;
    if self.page_table.contains_key(&page_id) {
      i = self.page_table[&page_id];
    } else {
      i = self.claim_frame()?;
      self.install_frame(i, page_id);
      self.frames[i].pin_count = 0;
    }

    self.frames[i].data.copy_from_slice(src);
    self.frames[i].dirty = true;
    self.frames[i].referenced = true;

    Ok(())
  }

  pub fn new_page(&mut self) -> Result<(u64, usize)> {
    let i = self.claim_frame()?;

    let page_id = self.pager.allocate_page().map_err(|e| {
      self.release_frame(i);
      PoolError::Pager(e)
    })?;

    if self.page_table.contains_key(&page_id) {
      let old = self.page_table[&page_id];
      if self.frames[old].pin_count > 0 {
        self.release_frame(i);
        return Err(PoolError::PagePinned { page_id });
      }

      self.page_table.remove(&page_id);
      self.release_frame(old);
    }

    self.frames[i].data.fill(0);
    self.install_frame(i, page_id);

    Ok((page_id, i))
  }

  pub fn free_page(&mut self, page_id: u64) -> Result<()> {
    self.check_page_id(page_id)?;
    let slot = self.page_table.get(&page_id).copied();
    if let Some(i) = slot
      && self.frames[i].pin_count > 0
    {
      return Err(PoolError::PagePinned { page_id });
    }

    if let Err(e) = self.pager.free_page(page_id) {
      if let Some(i) = slot {
        self.frames[i].dirty = true;
      }
      return Err(PoolError::Pager(e));
    }

    if let Some(i) = slot {
      self.page_table.remove(&page_id);
      self.release_frame(i);
    }

    Ok(())
  }

  pub fn flush_page(&mut self, page_id: u64) -> Result<()> {
    if !self.page_table.contains_key(&page_id) {
      return Err(PoolError::NotResident { page_id });
    }

    self.flush_frame(self.page_table[&page_id])
  }

  pub fn flush_all(&mut self) -> Result<()> {
    let mut dirty: Vec<usize> = (0..self.frames.len())
      .filter(|&i| self.frames[i].dirty)
      .collect();

    dirty.sort_unstable_by_key(|&i| self.frames[i].page_id);

    for frame_idx in dirty {
      self.flush_frame(frame_idx)?;
    }

    Ok(())
  }

  pub fn commit(&mut self) -> Result<()> {
    self.flush_all()?;
    self.pager.commit()?;
    self.in_txn = false;
    
    Ok(())
  }

  pub fn rollback(&mut self) -> Result<()> {
    if let Some(f) = self.frames.iter().find(|f| f.pin_count > 0) {
      return Err(PoolError::PagePinned { page_id: f.page_id });
    }

    self.page_table.clear();
    for f in &mut self.frames {
      *f = Frame::default();
    }
    self.free_list = (0..self.frames.len()).rev().collect();
    self.clock_hand = 0;
    self.in_txn = false;
    self.pager.rollback()?;

    Ok(())
  }

  pub fn close(&mut self) -> Result<()> {
    if self.in_txn {
      self.rollback()?;
    }
    
    for f in &self.frames {
      if f.pin_count > 0 {
        return Err(PoolError::PagePinned { page_id: f.page_id });
      }
    }
    
    self.commit()
  }

  pub fn num_pages(&self) -> u64 {
    self.pager.num_pages()
  }

  pub fn header(&self) -> &DbHeader {
    self.pager.header()
  }

  pub fn set_catalog_root(&mut self, root: u64) -> Result<()> {
    if self.pager.header.catalog_root == root {
      return Ok(());
    }

    Ok(self.pager.set_catalog_root(root)?)
  }

  pub fn allocate_page(&mut self) -> Result<u64> {
    let (id, _) = self.new_page()?;
    self.unpin_page(id, false)?;

    Ok(id)
  }

  pub fn begin(&mut self) -> Result<()> {
    if self.in_txn {
      return Err(PoolError::TransactionActive);
    }
    self.in_txn = true;
    
    Ok(())
  }
}

#[cfg(test)]
mod tests {
  use std::{collections::BTreeMap, path::PathBuf, sync::atomic::{AtomicU64, Ordering}};

  use crate::storage::paging::pager::HEADER_VERSION;

  use super::*;

  struct TempDb(PathBuf);

  impl TempDb {
    fn new() -> Self {
      static NEXT: AtomicU64 = AtomicU64::new(0);
      let n = NEXT.fetch_add(1, Ordering::Relaxed);
      let path =
        std::env::temp_dir().join(format!("pool-test-{}-{n}.db", std::process::id()));
      let _ = std::fs::remove_file(&path);
      Self(path)
    }

    fn pool(&self, frames: usize) -> BufferPool {
      BufferPool::new(Pager::open(&self.0).unwrap(), frames)
    }
  }

  impl Drop for TempDb {
    fn drop(&mut self) {
      let _ = std::fs::remove_file(&self.0);
      let _ = std::fs::remove_file(Pager::wal_path(&self.0));
    }
  }

  fn page(byte: u8) -> [u8; PAGE_SIZE_USIZE] {
    [byte; PAGE_SIZE_USIZE]
  }

  fn is_filled(buf: &[u8; PAGE_SIZE_USIZE], byte: u8) -> bool {
    buf.iter().all(|&b| b == byte)
  }

  fn read(pool: &mut BufferPool, id: u64) -> [u8; PAGE_SIZE_USIZE] {
    let mut buf = page(0);
    pool.read_page(id, &mut buf).unwrap();
    buf
  }

  fn on_disk(pool: &mut BufferPool, id: u64) -> [u8; PAGE_SIZE_USIZE] {
    let mut buf = page(0);
    pool.pager.read_page(id, &mut buf).unwrap();
    buf
  }

  fn new_filled(pool: &mut BufferPool, byte: u8) -> u64 {
    let id = pool.allocate_page().unwrap();
    pool.write_page(id, &page(byte)).unwrap();
    id
  }

  fn frame_of(pool: &BufferPool, id: u64) -> &Frame {
    &pool.frames[pool.page_table[&id]]
  }

  fn assert_consistent(pool: &BufferPool) {
    for (&pid, &idx) in &pool.page_table {
      assert_eq!(
        pool.frames[idx].page_id, pid,
        "page table points at wrong frame"
      );
    }
    for &idx in &pool.free_list {
      let f = &pool.frames[idx];
      assert_eq!(f.page_id, NO_PAGE, "free frame still owns a page");
      assert_eq!(f.pin_count, 0, "free frame is pinned");
      assert!(!f.dirty, "free frame is dirty");
    }
    let resident = pool.frames.iter().filter(|f| f.page_id != NO_PAGE).count();
    assert_eq!(
      resident,
      pool.page_table.len(),
      "resident frames != page table size"
    );
    assert_eq!(
      pool.free_list.len() + pool.page_table.len(),
      pool.frames.len(),
      "a frame is lost or counted twice"
    );
  }

  struct Rng(u64);

  impl Rng {
    fn next(&mut self) -> u64 {
      self.0 ^= self.0 << 13;
      self.0 ^= self.0 >> 7;
      self.0 ^= self.0 << 17;
      self.0
    }

    fn below(&mut self, n: usize) -> usize {
      (self.next() % n as u64) as usize
    }
  }

  #[test]
  fn new_pool_starts_empty() {
    let db = TempDb::new();
    let pool = db.pool(3);
    assert_eq!(pool.frames.len(), 3);
    assert_eq!(pool.free_list.len(), 3);
    assert!(pool.page_table.is_empty());
    assert_consistent(&pool);
  }

  #[test]
  #[should_panic]
  fn zero_capacity_is_rejected() {
    let db = TempDb::new();
    let _ = db.pool(0);
  }

  #[test]
  fn write_then_read_round_trips() {
    let db = TempDb::new();
    let mut pool = db.pool(4);
    let id = pool.allocate_page().unwrap();
    pool.write_page(id, &page(0xAB)).unwrap();
    assert!(is_filled(&read(&mut pool, id), 0xAB));
    assert_consistent(&pool);
  }

  #[test]
  fn read_leaves_nothing_pinned() {
    let db = TempDb::new();
    let mut pool = db.pool(4);
    let id = new_filled(&mut pool, 1);
    read(&mut pool, id);
    assert_eq!(frame_of(&pool, id).pin_count, 0);
    assert!(frame_of(&pool, id).referenced);
  }

  #[test]
  fn writes_are_deferred_until_flush() {
    let db = TempDb::new();
    let mut pool = db.pool(4);
    let id = pool.allocate_page().unwrap();
    pool.write_page(id, &page(7)).unwrap();

    assert!(frame_of(&pool, id).dirty);
    assert_eq!(frame_of(&pool, id).pin_count, 0);
    assert!(
      is_filled(&on_disk(&mut pool, id), 0),
      "write reached disk too early"
    );

    pool.flush_page(id).unwrap();
    assert!(!frame_of(&pool, id).dirty);
    assert!(is_filled(&on_disk(&mut pool, id), 7));
  }

  #[test]
  fn fetch_pins_once_per_call() {
    let db = TempDb::new();
    let mut pool = db.pool(4);
    let id = pool.allocate_page().unwrap();

    let a = pool.fetch_page(id).unwrap();
    let b = pool.fetch_page(id).unwrap();
    assert_eq!(a, b);
    assert_eq!(pool.frames[a].pin_count, 2);

    pool.unpin_page(id, false).unwrap();
    pool.unpin_page(id, false).unwrap();
    assert_eq!(pool.frames[a].pin_count, 0);
    assert!(matches!(
      pool.unpin_page(id, false),
      Err(PoolError::NotPinned { page_id }) if page_id == id
    ));
  }

  #[test]
  fn unpinning_an_uncached_page_fails() {
    let db = TempDb::new();
    let mut pool = db.pool(4);
    assert!(matches!(
      pool.unpin_page(5, false),
      Err(PoolError::NotResident { page_id: 5 })
    ));
  }

  #[test]
  fn dirty_flag_is_sticky() {
    let db = TempDb::new();
    let mut pool = db.pool(4);
    let id = pool.allocate_page().unwrap();

    pool.fetch_page(id).unwrap();
    pool.unpin_page(id, true).unwrap();
    assert!(frame_of(&pool, id).dirty);

    pool.fetch_page(id).unwrap();
    pool.unpin_page(id, false).unwrap();
    assert!(
      frame_of(&pool, id).dirty,
      "a clean unpin must not clear dirty"
    );
  }

  #[test]
  fn invalid_page_ids_are_rejected() {
    let db = TempDb::new();
    let mut pool = db.pool(4);
    let past = pool.num_pages();
    let mut buf = page(0);

    assert!(matches!(
      pool.read_page(NO_PAGE, &mut buf),
      Err(PoolError::Pager(PagerError::ReservedPageZero))
    ));
    assert!(matches!(
      pool.read_page(past, &mut buf),
      Err(PoolError::Pager(PagerError::PageOutOfBounds { page_id, page_count }))
        if page_id == past && page_count == past
    ));
    assert!(matches!(
      pool.write_page(NO_PAGE, &buf),
      Err(PoolError::Pager(PagerError::ReservedPageZero))
    ));
    assert!(matches!(
      pool.write_page(past, &buf),
      Err(PoolError::Pager(PagerError::PageOutOfBounds { .. }))
    ));
    assert!(matches!(
      pool.free_page(NO_PAGE),
      Err(PoolError::Pager(PagerError::ReservedPageZero))
    ));
    assert!(matches!(
      pool.free_page(past),
      Err(PoolError::Pager(PagerError::PageOutOfBounds { .. }))
    ));

    assert!(pool.page_table.is_empty());
    assert_consistent(&pool);
  }

  #[test]
  fn eviction_writes_dirty_pages_back() {
    let db = TempDb::new();
    let mut pool = db.pool(2);
    let ids: Vec<u64> = (0..6u8).map(|b| new_filled(&mut pool, b + 1)).collect();

    assert!(pool.page_table.len() <= 2);
    assert_consistent(&pool);

    let mut evicted = 0;
    for (n, &id) in ids.iter().enumerate() {
      if !pool.page_table.contains_key(&id) {
        evicted += 1;
        assert!(
          is_filled(&on_disk(&mut pool, id), n as u8 + 1),
          "page {id} lost on eviction"
        );
      }
    }
    assert!(evicted >= 4);

    for (n, &id) in ids.iter().enumerate() {
      assert!(is_filled(&read(&mut pool, id), n as u8 + 1));
    }
    assert_consistent(&pool);
  }

  #[test]
  fn clock_skips_referenced_frames_and_clears_their_bit() {
    let db = TempDb::new();
    let mut pool = db.pool(3);
    let p1 = pool.allocate_page().unwrap();
    let p2 = pool.allocate_page().unwrap();
    let p3 = pool.allocate_page().unwrap();

    let (i1, i2, i3) = (
      pool.page_table[&p1],
      pool.page_table[&p2],
      pool.page_table[&p3],
    );
    pool.frames[i1].referenced = true;
    pool.frames[i2].referenced = false;
    pool.frames[i3].referenced = true;
    pool.clock_hand = i1;

    let p4 = pool.allocate_page().unwrap();

    assert!(
      !pool.page_table.contains_key(&p2),
      "unreferenced page should be the victim"
    );
    assert!(pool.page_table.contains_key(&p1));
    assert!(pool.page_table.contains_key(&p3));
    assert_eq!(pool.page_table[&p4], i2);
    assert!(
      !pool.frames[i1].referenced,
      "second chance should clear the bit"
    );
    assert!(
      pool.frames[i3].referenced,
      "frame past the victim must be untouched"
    );
    assert_consistent(&pool);
  }

  #[test]
  fn pinned_pages_block_eviction_until_released() {
    let db = TempDb::new();
    let mut pool = db.pool(2);
    let a = pool.allocate_page().unwrap();
    let b = pool.allocate_page().unwrap();
    let c = pool.allocate_page().unwrap();

    pool.fetch_page(a).unwrap();
    pool.fetch_page(b).unwrap();
    let pages = pool.num_pages();

    assert!(matches!(pool.fetch_page(c), Err(PoolError::PoolExhausted)));
    assert!(matches!(pool.new_page(), Err(PoolError::PoolExhausted)));
    assert!(matches!(
      pool.write_page(c, &page(1)),
      Err(PoolError::PoolExhausted)
    ));
    assert_eq!(pool.num_pages(), pages, "failed new_page must not allocate");
    assert_consistent(&pool);

    pool.unpin_page(a, false).unwrap();
    pool.fetch_page(c).unwrap();
    assert!(
      !pool.page_table.contains_key(&a),
      "unpinned page should be evicted"
    );
    assert!(pool.page_table.contains_key(&b), "pinned page must stay");
    assert_consistent(&pool);
  }

  #[test]
  fn new_page_is_zeroed_pinned_and_clean() {
    let db = TempDb::new();
    let mut pool = db.pool(4);
    let (id, i) = pool.new_page().unwrap();

    assert_eq!(id, pool.num_pages() - 1);
    let f = &pool.frames[i];
    assert_eq!(f.page_id, id);
    assert_eq!(f.pin_count, 1);
    assert!(!f.dirty);
    assert!(is_filled(&f.data, 0));

    pool.unpin_page(id, false).unwrap();
  }

  #[test]
  fn new_page_clears_a_recycled_frame() {
    let db = TempDb::new();
    let mut pool = db.pool(1);
    new_filled(&mut pool, 0xFF);

    let (id, i) = pool.new_page().unwrap();
    assert!(
      is_filled(&pool.frames[i].data, 0),
      "old page contents leaked into new page"
    );
    pool.unpin_page(id, false).unwrap();
    assert_consistent(&pool);
  }

  #[test]
  fn allocate_page_returns_it_unpinned() {
    let db = TempDb::new();
    let mut pool = db.pool(4);
    let id = pool.allocate_page().unwrap();
    assert_eq!(frame_of(&pool, id).pin_count, 0);
    assert!(!frame_of(&pool, id).dirty);
  }

  #[test]
  fn freed_page_leaves_the_cache_and_comes_back_zeroed() {
    let db = TempDb::new();
    let mut pool = db.pool(4);
    let id = new_filled(&mut pool, 9);

    pool.free_page(id).unwrap();
    assert!(!pool.page_table.contains_key(&id));
    assert_eq!(pool.header().freelist_head, id);
    assert_consistent(&pool);

    let again = pool.allocate_page().unwrap();
    assert_eq!(again, id, "freelist should hand the page back");
    assert!(
      is_filled(&read(&mut pool, again), 0),
      "stale data survived free + allocate"
    );

    pool.flush_all().unwrap();
    assert!(is_filled(&on_disk(&mut pool, again), 0));
  }

  #[test]
  fn freeing_a_pinned_page_is_refused() {
    let db = TempDb::new();
    let mut pool = db.pool(4);
    let id = new_filled(&mut pool, 7);
    pool.fetch_page(id).unwrap();

    assert!(matches!(
      pool.free_page(id),
      Err(PoolError::PagePinned { page_id }) if page_id == id
    ));
    assert!(pool.page_table.contains_key(&id));
    assert_eq!(pool.header().freelist_head, NO_PAGE);
  }

  #[test]
  fn failed_free_keeps_the_cached_copy_dirty() {
    let db = TempDb::new();
    let mut pool = db.pool(4);
    let id = new_filled(&mut pool, 1);
    pool.free_page(id).unwrap();

    pool.write_page(id, &page(2)).unwrap();
    assert!(matches!(
      pool.free_page(id),
      Err(PoolError::Pager(PagerError::DoubleFree { page_id })) if page_id == id
    ));
    assert!(frame_of(&pool, id).dirty);
    assert!(is_filled(&read(&mut pool, id), 2));
    assert_consistent(&pool);
  }

  #[test]
  fn reallocation_drops_a_stale_cached_copy() {
    let db = TempDb::new();
    let mut pool = db.pool(4);
    let id = new_filled(&mut pool, 5);
    pool.free_page(id).unwrap();

    pool.fetch_page(id).unwrap();
    pool.unpin_page(id, false).unwrap();
    assert!(pool.page_table.contains_key(&id));

    let again = pool.allocate_page().unwrap();
    assert_eq!(again, id);
    assert!(is_filled(&read(&mut pool, id), 0));
    assert_consistent(&pool);
  }

  #[test]
  fn reallocating_a_pinned_stale_page_fails_cleanly() {
    let db = TempDb::new();
    let mut pool = db.pool(4);
    let id = new_filled(&mut pool, 5);
    pool.free_page(id).unwrap();
    pool.fetch_page(id).unwrap();

    assert!(matches!(
      pool.allocate_page(),
      Err(PoolError::PagePinned { page_id }) if page_id == id
    ));
    assert_consistent(&pool);
  }

  #[test]
  fn flush_page_requires_residency() {
    let db = TempDb::new();
    let mut pool = db.pool(4);
    assert!(matches!(
      pool.flush_page(1),
      Err(PoolError::NotResident { page_id: 1 })
    ));
  }

  #[test]
  fn flush_all_writes_every_dirty_page() {
    let db = TempDb::new();
    let mut pool = db.pool(8);
    let ids: Vec<u64> = (1..=5u8).map(|b| new_filled(&mut pool, b)).collect();
    assert!(pool.frames.iter().any(|f| f.dirty));

    pool.flush_all().unwrap();

    assert!(pool.frames.iter().all(|f| !f.dirty));
    for (n, &id) in ids.iter().enumerate() {
      assert!(is_filled(&on_disk(&mut pool, id), n as u8 + 1));
    }
  }

  #[test]
  fn close_refuses_while_pages_are_pinned() {
    let db = TempDb::new();
    let mut pool = db.pool(4);
    let id = new_filled(&mut pool, 3);
    pool.fetch_page(id).unwrap();

    assert!(matches!(
      pool.close(),
      Err(PoolError::PagePinned { page_id }) if page_id == id
    ));

    pool.unpin_page(id, false).unwrap();
    pool.close().unwrap();
  }

  #[test]
  fn sync_makes_data_visible_to_another_pager() {
    let db = TempDb::new();
    let mut pool = db.pool(4);
    let id = new_filled(&mut pool, 4);
    pool.commit().unwrap();

    let mut other = Pager::open(&db.0).unwrap();
    let mut buf = page(0);
    other.read_page(id, &mut buf).unwrap();
    assert!(is_filled(&buf, 4));
  }

  #[test]
  fn dropping_the_pool_keeps_committed_pages() {
    let db = TempDb::new();
    let id = {
      let mut pool = db.pool(2);
      let id = new_filled(&mut pool, 6);
      pool.commit().unwrap();
      id
    };

    let mut pool = db.pool(2);
    assert!(is_filled(&read(&mut pool, id), 6));
  }

  #[test]
  fn dropping_the_pool_discards_uncommitted_pages() {
    let db = TempDb::new();
    let id = {
      let mut pool = db.pool(2);
      let id = new_filled(&mut pool, 6);
      pool.flush_all().unwrap();
      id
    };

    let mut pool = db.pool(2);
    assert_eq!(pool.num_pages(), 1);
    assert!(matches!(
      pool.read_page(id, &mut page(0)),
      Err(PoolError::Pager(PagerError::PageOutOfBounds { .. }))
    ));
  }

  #[test]
  fn set_catalog_root_persists_with_the_commit() {
    let db = TempDb::new();
    let mut pool = db.pool(4);
    let id = new_filled(&mut pool, 8);

    pool.set_catalog_root(id).unwrap();
    assert_eq!(pool.header().catalog_root, id);
    assert!(
      frame_of(&pool, id).dirty,
      "setting the root must not flush anything by itself"
    );

    pool.commit().unwrap();
    assert!(!frame_of(&pool, id).dirty);
    assert!(is_filled(&on_disk(&mut pool, id), 8));
    drop(pool);

    let mut pool = db.pool(4);
    assert_eq!(pool.header().catalog_root, id);
    assert!(is_filled(&read(&mut pool, id), 8));
  }

  #[test]
  fn uncommitted_catalog_root_is_forgotten() {
    let db = TempDb::new();
    {
      let mut pool = db.pool(4);
      let id = new_filled(&mut pool, 8);
      pool.set_catalog_root(id).unwrap();
    }

    let pool = db.pool(4);
    assert_eq!(pool.header().catalog_root, NO_PAGE);
  }

  #[test]
  fn set_catalog_root_to_same_value_does_nothing() {
    let db = TempDb::new();
    let mut pool = db.pool(4);
    let root = new_filled(&mut pool, 1);
    pool.set_catalog_root(root).unwrap();

    let other = new_filled(&mut pool, 2);
    pool.set_catalog_root(root).unwrap();
    assert!(frame_of(&pool, other).dirty, "no-op call must not flush");
  }

  #[test]
  fn commit_survives_a_crash() {
    let db = TempDb::new();
    let ids: Vec<u64> = {
      let mut pool = db.pool(4);
      let ids = (1..=6u8).map(|b| new_filled(&mut pool, b)).collect();
      pool.commit().unwrap();
      std::mem::forget(pool);
      ids
    };

    let mut pool = db.pool(4);
    for (n, &id) in ids.iter().enumerate() {
      assert!(is_filled(&read(&mut pool, id), n as u8 + 1));
    }
  }

  #[test]
  fn rollback_discards_changes_and_drops_every_frame() {
    let db = TempDb::new();
    let mut pool = db.pool(4);
    let kept = new_filled(&mut pool, 1);
    pool.commit().unwrap();

    pool.write_page(kept, &page(2)).unwrap();
    pool.flush_all().unwrap();
    let gone = new_filled(&mut pool, 3);
    assert!(is_filled(&read(&mut pool, kept), 2));

    pool.rollback().unwrap();

    assert_consistent(&pool);
    assert!(pool.page_table.is_empty());
    assert!(is_filled(&read(&mut pool, kept), 1));
    assert_eq!(pool.num_pages(), kept + 1);
    assert!(matches!(
      pool.read_page(gone, &mut page(0)),
      Err(PoolError::Pager(PagerError::PageOutOfBounds { .. }))
    ));
  }

  #[test]
  fn rollback_refuses_while_pages_are_pinned() {
    let db = TempDb::new();
    let mut pool = db.pool(4);
    let id = new_filled(&mut pool, 5);
    pool.fetch_page(id).unwrap();

    assert!(matches!(
      pool.rollback(),
      Err(PoolError::PagePinned { page_id }) if page_id == id
    ));
    pool.unpin_page(id, false).unwrap();
    pool.rollback().unwrap();
  }

  #[test]
  fn evicted_uncommitted_pages_stay_readable_and_roll_back() {
    let db = TempDb::new();
    let mut pool = db.pool(2);
    let ids: Vec<u64> = (1..=8u8).map(|b| new_filled(&mut pool, b)).collect();

    for (n, &id) in ids.iter().enumerate() {
      assert!(is_filled(&read(&mut pool, id), n as u8 + 1), "page {id}");
    }

    pool.rollback().unwrap();
    assert_eq!(pool.num_pages(), 1);
    assert_consistent(&pool);
  }

  #[test]
  fn pool_is_usable_after_rollback() {
    let db = TempDb::new();
    let mut pool = db.pool(2);
    new_filled(&mut pool, 1);
    pool.rollback().unwrap();

    let id = new_filled(&mut pool, 7);
    pool.commit().unwrap();
    assert_eq!(id, 1);
    assert!(is_filled(&read(&mut pool, id), 7));
  }

  #[test]
  fn freeing_a_page_is_undone_by_rollback() {
    let db = TempDb::new();
    let mut pool = db.pool(4);
    let id = new_filled(&mut pool, 9);
    pool.commit().unwrap();

    pool.free_page(id).unwrap();
    pool.rollback().unwrap();

    assert_eq!(pool.header().freelist_head, NO_PAGE);
    assert!(is_filled(&read(&mut pool, id), 9));
  }

  #[test]
  fn num_pages_and_header_delegate_to_the_pager() {
    let db = TempDb::new();
    let mut pool = db.pool(4);
    let before = pool.num_pages();
    assert_eq!(before, pool.pager.num_pages());

    pool.allocate_page().unwrap();
    assert_eq!(pool.num_pages(), before + 1);
    assert_eq!(pool.header().page_count, pool.num_pages());
  }

  #[test]
  fn random_operations_match_model() {
    for seed in 1..=20u64 {
      let db = TempDb::new();
      let mut pool = db.pool(4);
      let mut model: BTreeMap<u64, u8> = BTreeMap::new();
      let mut rng = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);

      for step in 0..600 {
        let at = format!("seed {seed}, step {step}");
        let ids: Vec<u64> = model.keys().copied().collect();
        let mut op = rng.below(10);
        if ids.is_empty() {
          op = 0;
        }

        match op {
          0..=2 => {
            let id = pool.allocate_page().expect(&at);
            assert!(
              !model.contains_key(&id),
              "{at}: allocator returned a live page"
            );
            model.insert(id, 0);
          }
          3..=5 => {
            let id = ids[rng.below(ids.len())];
            let byte = rng.next() as u8;
            pool.write_page(id, &page(byte)).expect(&at);
            model.insert(id, byte);
          }
          6..=7 => {
            let id = ids[rng.below(ids.len())];
            assert!(
              is_filled(&read(&mut pool, id), model[&id]),
              "{at}: page {id}"
            );
          }
          8 => {
            let id = ids[rng.below(ids.len())];
            pool.free_page(id).expect(&at);
            model.remove(&id);
          }
          _ => {
            if rng.below(2) == 0 {
              pool.flush_all().expect(&at);
            } else {
              pool.commit().expect(&at);
            }
          }
        }

        assert_consistent(&pool);
      }

      pool.flush_all().unwrap();
      for (&id, &byte) in &model {
        assert!(
          is_filled(&on_disk(&mut pool, id), byte),
          "seed {seed}: page {id} on disk"
        );
      }

      pool.close().unwrap();
      drop(pool);

      let mut pool = db.pool(4);
      for (&id, &byte) in &model {
        assert!(
          is_filled(&read(&mut pool, id), byte),
          "seed {seed}: page {id} after reopen"
        );
      }
    }
  }

  #[test]
  fn ops_after_begin_are_invisible_on_crash_until_commit() {
    let db = TempDb::new();

    let (p1, p2) = {
      let mut pool = db.pool(4);
      let base = new_filled(&mut pool, 10);
      pool.set_catalog_root(base).unwrap();
      pool.commit().unwrap();

      pool.begin().unwrap();
      assert!(pool.in_txn);
      let a = new_filled(&mut pool, 20);
      let b = new_filled(&mut pool, 30);
      pool.set_catalog_root(b).unwrap();

      std::mem::forget(pool);
      (a, b)
    };

    {
      let mut pool = db.pool(4);
      assert!(!pool.in_txn);
      assert_eq!(pool.header().catalog_root, 1);
      assert!(matches!(
        pool.read_page(p1, &mut page(0)),
        Err(PoolError::Pager(PagerError::PageOutOfBounds { .. }))
      ));
      assert!(matches!(
        pool.read_page(p2, &mut page(0)),
        Err(PoolError::Pager(PagerError::PageOutOfBounds { .. }))
      ));
    }

    let (p1, p2) = {
      let mut pool = db.pool(4);
      pool.begin().unwrap();
      let a = new_filled(&mut pool, 20);
      let b = new_filled(&mut pool, 30);
      pool.set_catalog_root(b).unwrap();
      pool.commit().unwrap();

      std::mem::forget(pool);
      (a, b)
    };

    {
      let mut pool = db.pool(4);
      assert_eq!(pool.header().catalog_root, p2);
      assert!(is_filled(&read(&mut pool, 1), 10));
      assert!(is_filled(&read(&mut pool, p1), 20));
      assert!(is_filled(&read(&mut pool, p2), 30));
    }
  }

  #[test]
  fn begin_inserts_and_rollback_restores_state() {
    let db = TempDb::new();
    let mut pool = db.pool(4);

    let initial_root = new_filled(&mut pool, 1);
    let initial_page = new_filled(&mut pool, 2);
    pool.set_catalog_root(initial_root).unwrap();
    pool.commit().unwrap();
    let pages_before = pool.num_pages();

    pool.begin().unwrap();
    let ins1 = new_filled(&mut pool, 11);
    let ins2 = new_filled(&mut pool, 22);
    let ins3 = new_filled(&mut pool, 33);
    pool.set_catalog_root(ins3).unwrap();
    assert!(is_filled(&read(&mut pool, ins1), 11));
    assert!(is_filled(&read(&mut pool, ins2), 22));
    assert!(is_filled(&read(&mut pool, ins3), 33));

    pool.rollback().unwrap();
    assert_consistent(&pool);
    assert_eq!(pool.num_pages(), pages_before);
    assert_eq!(pool.header().catalog_root, initial_root);
    assert!(is_filled(&read(&mut pool, initial_root), 1));
    assert!(is_filled(&read(&mut pool, initial_page), 2));
    for id in [ins1, ins2, ins3] {
      assert!(matches!(
        pool.read_page(id, &mut page(0)),
        Err(PoolError::Pager(PagerError::PageOutOfBounds { .. }))
      ));
    }
  }

  #[test]
  fn second_begin_returns_transaction_active() {
    let db = TempDb::new();
    let mut pool = db.pool(4);

    pool.begin().unwrap();
    assert!(matches!(pool.begin(), Err(PoolError::TransactionActive)));
  }

  #[test]
  fn failed_op_in_transaction_keeps_txn_open_and_rollback_recovers() {
    let db = TempDb::new();
    let mut pool = db.pool(4);

    let baseline = new_filled(&mut pool, 42);
    pool.set_catalog_root(baseline).unwrap();
    pool.commit().unwrap();
    let pages_before = pool.num_pages();

    pool.begin().unwrap();
    let staged = new_filled(&mut pool, 99);

    pool.pager.header.version = 99;
    let err = pool.set_catalog_root(staged);
    assert!(err.is_err(), "expected operation to fail with invalid header version");

    assert!(pool.in_txn);
    assert!(matches!(pool.begin(), Err(PoolError::TransactionActive)));

    pool.pager.header.version = HEADER_VERSION;
    pool.rollback().unwrap();

    assert_consistent(&pool);
    assert_eq!(pool.num_pages(), pages_before);
    assert_eq!(pool.header().catalog_root, baseline);
    assert!(is_filled(&read(&mut pool, baseline), 42));
    assert!(matches!(
      pool.read_page(staged, &mut page(0)),
      Err(PoolError::Pager(PagerError::PageOutOfBounds { .. }))
    ));

    pool.begin().unwrap();
    let recovered = new_filled(&mut pool, 77);
    pool.commit().unwrap();
    assert!(is_filled(&read(&mut pool, recovered), 77));
  }

  #[test]
  fn close_rolls_back_open_transaction() {
    let db = TempDb::new();

    let staged = {
      let mut pool = db.pool(4);
      let base = new_filled(&mut pool, 10);
      pool.set_catalog_root(base).unwrap();
      pool.commit().unwrap();

      pool.begin().unwrap();
      let staged = new_filled(&mut pool, 20);

      pool.close().unwrap();
      assert!(!pool.in_txn);
      staged
    };

    let mut pool = db.pool(4);
    assert_eq!(pool.header().catalog_root, 1);
    assert!(is_filled(&read(&mut pool, 1), 10));
    assert!(matches!(
      pool.read_page(staged, &mut page(0)),
      Err(PoolError::Pager(PagerError::PageOutOfBounds { .. }))
    ));
  }
}
