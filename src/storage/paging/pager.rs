use std::{error::Error, fmt, fs::File, io, os::unix::fs::FileExt, path::{Path, PathBuf}};

use crate::storage::wal::{Wal, WalError};

const PAGE_SIZE: u64 = 4096;
pub const PAGE_SIZE_USIZE: usize = PAGE_SIZE as usize;

const HEADER_MAGIC: &[u8; 8] = b"TINYDB00";
pub const HEADER_VERSION: u32 = 1;
const HEADER_LEN: usize = 8 + 4 + 4 + 8 + 8 + 8; // 40 bytes
pub const NO_PAGE: u64 = 0;

/*
 *  0         4         8
 *  +---------+---------+
 *  |       magic       |
 *  +---------+---------+
 *  |   ver   |page_size|
 *  +---------+---------+
 *  |   catalog_root    |
 *  +---------+---------+
 *  |   freelist_head   |
 *  +---------+---------+
 *  |    page_count     |
 *  +---------+---------+
 *  0         4         8
 */

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DbHeader {
  pub magic: [u8; 8],     // 00..08 (8 bytes)
  pub version: u32,       // 08..12 (4 bytes)
  pub page_size: u32,     // 12..16 (4 bytes)
  pub catalog_root: u64,  // 16..24 (8 bytes)
  pub freelist_head: u64, // 24..32 (8 bytes)
  pub page_count: u64,    // 32..40 (8 bytes)
}

impl DbHeader {
  pub fn new(page_count: u64) -> Self {
    Self {
      magic: *HEADER_MAGIC,
      version: HEADER_VERSION,
      page_size: PAGE_SIZE as u32,
      catalog_root: NO_PAGE,
      freelist_head: NO_PAGE,
      page_count,
    }
  }

  pub fn to_bytes(&self) -> [u8; HEADER_LEN] {
    let mut out = [0u8; HEADER_LEN];
    out[0..8].copy_from_slice(&self.magic);
    out[8..12].copy_from_slice(&self.version.to_le_bytes());
    out[12..16].copy_from_slice(&self.page_size.to_le_bytes());
    out[16..24].copy_from_slice(&self.catalog_root.to_le_bytes());
    out[24..32].copy_from_slice(&self.freelist_head.to_le_bytes());
    out[32..40].copy_from_slice(&self.page_count.to_le_bytes());

    out
  }

  pub fn from_bytes(buf: &[u8; HEADER_LEN]) -> Result<Self> {
    let mut magic = [0u8; 8];
    magic.copy_from_slice(&buf[0..8]);

    let version = u32::from_le_bytes(buf[8..12].try_into().unwrap());
    let page_size = u32::from_le_bytes(buf[12..16].try_into().unwrap());
    let catalog_root = u64::from_le_bytes(buf[16..24].try_into().unwrap());
    let freelist_head = u64::from_le_bytes(buf[24..32].try_into().unwrap());
    let page_count = u64::from_le_bytes(buf[32..40].try_into().unwrap());

    let header = Self {
      magic,
      version,
      page_size,
      catalog_root,
      freelist_head,
      page_count,
    };

    header.validate()?;
    Ok(header)
  }

  pub fn validate(&self) -> Result<()> {
    if &self.magic != HEADER_MAGIC {
      return Err(PagerError::CorruptHeader);
    }
    if self.version != HEADER_VERSION {
      return Err(PagerError::CorruptHeader);
    }
    if u64::from(self.page_size) != PAGE_SIZE {
      return Err(PagerError::CorruptHeader);
    }
    if self.page_count == 0 {
      return Err(PagerError::CorruptHeader);
    }

    Ok(())
  }
}

pub struct Pager {
  pub fd: File,
  pub file_len: u64,
  pub header: DbHeader,
  committed_header: DbHeader,
  pub wal: Wal,
}

#[derive(Debug)]
pub enum PagerError {
  Io(io::Error),
  PageOutOfBounds { page_id: u64, page_count: u64 },
  InvalidPageSize { file_len: u64, page_size: u64 },
  CorruptHeader,
  ReservedPageZero,
  CorruptFreelist { page_id: u64 },
  DoubleFree { page_id: u64 },
  Wal(WalError),
}

impl fmt::Display for PagerError {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    match self {
      PagerError::Io(error) => write!(f, "I/O error: {error}"),
      PagerError::PageOutOfBounds {
        page_id,
        page_count,
      } => {
        write!(
          f,
          "page {page_id} out of bounds (total pages: {page_count})"
        )
      }
      PagerError::InvalidPageSize {
        file_len,
        page_size,
      } => {
        write!(
          f,
          "file length {file_len} is not a multiple of page size {page_size}"
        )
      }
      PagerError::CorruptHeader => write!(f, "corrupt pager header"),
      PagerError::ReservedPageZero => write!(f, "page 0 is reserved"),
      PagerError::CorruptFreelist { page_id } => {
        write!(f, "corrupt freelist: bad page id {page_id}")
      }
      PagerError::DoubleFree { page_id } => {
        write!(f, "double free: page {page_id} is already in freelist")
      }
      PagerError::Wal(error) => write!(f, "WAL error: {error}"),
    }
  }
}
impl Error for PagerError {
  fn source(&self) -> Option<&(dyn Error + 'static)> {
    match self {
      PagerError::Io(err) => Some(err),
      PagerError::Wal(err) => Some(err),
      _ => None,
    }
  }
}

impl From<io::Error> for PagerError {
  fn from(err: io::Error) -> Self {
    Self::Io(err)
  }
}

impl From<WalError> for PagerError {
  fn from(err: WalError) -> Self {
    Self::Wal(err)
  }
}

pub type Result<T> = std::result::Result<T, PagerError>;

impl Pager {
  pub fn wal_path(db_path: &Path) -> PathBuf {
    let mut path = db_path.as_os_str().to_owned();
    path.push(".wal");
    PathBuf::from(path)
  }

  pub fn open<P: AsRef<Path>>(path: P) -> Result<Self> {
    let path = path.as_ref();
    let fd = File::options()
      .read(true)
      .write(true)
      .create(true)
      .truncate(false)
      .open(path)?;

    let wal = Wal::open(Self::wal_path(path), &fd)?;
    
    let file_len = fd.metadata()?.len();
    if file_len % PAGE_SIZE != 0 {
      return Err(PagerError::InvalidPageSize {
        file_len,
        page_size: PAGE_SIZE,
      });
    }

    if file_len == 0 {
      let header = DbHeader::new(1);
      let mut page0 = [0u8; PAGE_SIZE_USIZE];
      page0[..HEADER_LEN].copy_from_slice(&header.to_bytes());

      fd.write_all_at(&page0, 0)?;
      fd.sync_all()?;

      return Ok(Self {
        fd,
        file_len: PAGE_SIZE,
        committed_header: header.clone(),
        header,
        wal,
      });
    }

    let mut raw_header = [0u8; HEADER_LEN];
    fd.read_exact_at(&mut raw_header, 0)?;

    let header = DbHeader::from_bytes(&raw_header)?;
    let actual_pages = file_len.div_ceil(PAGE_SIZE);

    if header.page_count != actual_pages {
      return Err(PagerError::CorruptHeader);
    }

    Ok(Self {
      fd,
      file_len,
      committed_header: header.clone(),
      header,
      wal,
    })
  }

  pub fn num_pages(&self) -> u64 {
    self.file_len.div_ceil(PAGE_SIZE)
  }

  fn check_page_id(&self, page_id: u64) -> Result<()> {
    let page_count = self.num_pages();
    if page_id >= page_count {
      return Err(PagerError::PageOutOfBounds {
        page_id,
        page_count,
      });
    }

    Ok(())
  }

  pub fn len(&self) -> u64 {
    self.file_len
  }

  pub fn is_empty(&self) -> bool {
    self.file_len == 0
  }

  fn page_offset(&self, page_id: u64) -> Result<u64> {
    self.check_page_id(page_id)?;
    page_id
      .checked_mul(PAGE_SIZE)
      .ok_or(PagerError::PageOutOfBounds {
        page_id,
        page_count: self.num_pages(),
      })
  }

  pub fn read_page(&mut self, page_id: u64, buf: &mut [u8; PAGE_SIZE_USIZE]) -> Result<()> {
    let offset = self.page_offset(page_id)?;
    if self.wal.read_page(page_id, buf)? {
      return Ok(());
    }
    self.fd.read_exact_at(buf, offset)?;

    Ok(())
  }

  pub fn write_page(&mut self, page_id: u64, buf: &[u8; PAGE_SIZE_USIZE]) -> Result<()> {
    if page_id == 0 {
      return Err(PagerError::ReservedPageZero);
    }
    self.check_page_id(page_id)?;
    self.wal.append_frame(page_id, buf)?;

    Ok(())
  }

  pub fn allocate_page(&mut self) -> Result<u64> {
    let head = self.header.freelist_head;

    if head != NO_PAGE {
      let count = self.num_pages();
      if head >= count {
        return Err(PagerError::CorruptFreelist { page_id: head });
      }

      let mut buf = [0u8; PAGE_SIZE_USIZE];
      self.read_page(head, &mut buf)?;

      let next = u64::from_le_bytes(buf[0..8].try_into().unwrap());
      if next == head || (next != NO_PAGE && next >= count) {
        return Err(PagerError::CorruptFreelist { page_id: next });
      }

      self.header.freelist_head = next;
      let reused = self
        .check_header()
        .and_then(|_| self.write_page(head, &[0u8; PAGE_SIZE_USIZE]));
      if let Err(e) = reused {
        self.header.freelist_head = head;
        return Err(e);
      }

      return Ok(head);
    }

    let page_id = self.header.page_count;
    let old_len = self.file_len;
    let new_len = page_id
      .checked_add(1)
      .and_then(|n| n.checked_mul(PAGE_SIZE))
      .ok_or(PagerError::PageOutOfBounds {
        page_id,
        page_count: page_id,
      })?;

    self.file_len = new_len;
    self.header.page_count += 1;
    let extended = self
      .check_header()
      .and_then(|_| Ok(self.wal.append_frame(page_id, &[0u8; PAGE_SIZE_USIZE])?));
    if let Err(e) = extended {
      self.header.page_count -= 1;
      self.file_len = old_len;
      return Err(e);
    }

    Ok(page_id)
  }

  pub fn header(&self) -> &DbHeader {
    &self.header
  }

  fn check_header(&self) -> Result<()> {
    if self.header.page_count != self.num_pages() {
      return Err(PagerError::CorruptHeader);
    }

    self.header.validate()
  }

  pub fn set_catalog_root(&mut self, root: u64) -> Result<()> {
    let old = self.header.catalog_root;
    self.header.catalog_root = root;
    if let Err(e) = self.check_header() {
      self.header.catalog_root = old;
      return Err(e);
    }

    Ok(())
  }

  pub fn commit(&mut self) -> Result<()> {
    if self.wal.is_clean() && self.header == self.committed_header {
      return Ok(());
    }
    self.check_header()?;

    let mut page0 = [0u8; PAGE_SIZE_USIZE];
    page0[..HEADER_LEN].copy_from_slice(&self.header.to_bytes());
    self.wal.commit(&page0, self.header.page_count)?;
    self.committed_header = self.header.clone();

    if self.wal.needs_checkpoint() {
      let _ = self.wal.checkpoint(&self.fd);
    }

    Ok(())
  }

  pub fn rollback(&mut self) -> Result<()> {
    self.wal.rollback()?;

    let mut page0 = [0u8; PAGE_SIZE_USIZE];
    self.file_len = PAGE_SIZE;
    self.read_page(0, &mut page0)?;
    let header = DbHeader::from_bytes(page0[..HEADER_LEN].try_into().unwrap())?;

    self.file_len = header.page_count * PAGE_SIZE;
    self.committed_header = header.clone();
    self.header = header;

    Ok(())
  }

  pub fn checkpoint(&mut self) -> Result<()> {
    Ok(self.wal.checkpoint(&self.fd)?)
  }

  pub fn close(&mut self) -> Result<()> {
    Ok(self.wal.close(&self.fd)?)
  }

  pub fn free_page(&mut self, page_id: u64) -> Result<()> {
    if page_id == NO_PAGE {
      return Err(PagerError::ReservedPageZero);
    }
    self.check_page_id(page_id)?;

    let old_head = self.header.freelist_head;
    let mut curr = old_head;
    let total = self.num_pages();
    let mut steps = 0u64;

    while curr != NO_PAGE {
      if curr == page_id {
        return Err(PagerError::DoubleFree { page_id });
      }
      if curr >= total || steps >= total {
        return Err(PagerError::CorruptFreelist { page_id: curr });
      }
      steps += 1;

      let mut link_buf = [0u8; PAGE_SIZE_USIZE];
      self.read_page(curr, &mut link_buf)?;
      curr = u64::from_le_bytes(link_buf[0..8].try_into().unwrap());
    }

    let mut buf = [0u8; PAGE_SIZE_USIZE];
    buf[0..8].copy_from_slice(&old_head.to_le_bytes());

    self.header.freelist_head = page_id;
    let freed = self
      .check_header()
      .and_then(|_| self.write_page(page_id, &buf));
    if let Err(e) = freed {
      self.header.freelist_head = old_head;
      return Err(e);
    }

    Ok(())
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use std::{
    fs,
    path::PathBuf,
    sync::atomic::{AtomicU64, Ordering},
  };

  struct TempDb(PathBuf);

  impl TempDb {
    fn new() -> Self {
      static NEXT: AtomicU64 = AtomicU64::new(0);
      let n = NEXT.fetch_add(1, Ordering::Relaxed);
      let path =
        std::env::temp_dir().join(format!("tinydb-test-{}-{n}.db", std::process::id()));
      let _ = fs::remove_file(&path);
      Self(path)
    }

    fn open(&self) -> Result<Pager> {
      Pager::open(&self.0)
    }

    fn len(&self) -> u64 {
      fs::metadata(&self.0).unwrap().len()
    }
  }

  impl Drop for TempDb {
    fn drop(&mut self) {
      let _ = fs::remove_file(&self.0);
      let _ = fs::remove_file(Pager::wal_path(&self.0));
    }
  }

  fn page(byte: u8) -> [u8; PAGE_SIZE_USIZE] {
    [byte; PAGE_SIZE_USIZE]
  }

  fn link(next: u64) -> [u8; PAGE_SIZE_USIZE] {
    let mut buf = page(0);
    buf[0..8].copy_from_slice(&next.to_le_bytes());
    buf
  }

  fn read(pager: &mut Pager, id: u64) -> [u8; PAGE_SIZE_USIZE] {
    let mut buf = page(0xFF);
    pager.read_page(id, &mut buf).unwrap();
    buf
  }

  fn with_pages(db: &TempDb, n: u64) -> Pager {
    let mut pager = db.open().unwrap();
    for id in 1..=n {
      assert_eq!(pager.allocate_page().unwrap(), id);
    }
    pager
  }

  #[test]
  fn header_round_trips_with_expected_layout() {
    let mut header = DbHeader::new(7);
    header.catalog_root = 3;
    header.freelist_head = 5;
    let bytes = header.to_bytes();

    assert_eq!(&bytes[0..8], b"TINYDB00");
    assert_eq!(bytes[8..12], 1u32.to_le_bytes());
    assert_eq!(bytes[12..16], 4096u32.to_le_bytes());
    assert_eq!(bytes[16..24], 3u64.to_le_bytes());
    assert_eq!(bytes[24..32], 5u64.to_le_bytes());
    assert_eq!(bytes[32..40], 7u64.to_le_bytes());

    let decoded = DbHeader::from_bytes(&bytes).unwrap();
    assert_eq!(decoded.catalog_root, 3);
    assert_eq!(decoded.freelist_head, 5);
    assert_eq!(decoded.page_count, 7);
  }

  #[test]
  fn header_rejects_each_invalid_field() {
    for offset in [0, 8, 12] {
      let mut bytes = DbHeader::new(1).to_bytes();
      bytes[offset] ^= 0xFF;
      assert!(
        matches!(DbHeader::from_bytes(&bytes), Err(PagerError::CorruptHeader)),
        "offset {offset}"
      );
    }
    let bytes = DbHeader::new(0).to_bytes();
    assert!(matches!(
      DbHeader::from_bytes(&bytes),
      Err(PagerError::CorruptHeader)
    ));
  }

  #[test]
  fn open_initializes_new_file() {
    let db = TempDb::new();
    let mut pager = db.open().unwrap();

    assert_eq!(db.len(), PAGE_SIZE);
    assert_eq!(pager.len(), PAGE_SIZE);
    assert!(!pager.is_empty());
    assert_eq!(pager.num_pages(), 1);
    assert_eq!(pager.header().freelist_head, NO_PAGE);
    let page0 = read(&mut pager, 0);
    assert_eq!(page0[..HEADER_LEN], DbHeader::new(1).to_bytes());
    assert!(page0[HEADER_LEN..].iter().all(|&b| b == 0));
  }

  #[test]
  fn open_rejects_partial_page() {
    let db = TempDb::new();
    fs::write(&db.0, [0u8; 100]).unwrap();
    assert!(matches!(
      db.open(),
      Err(PagerError::InvalidPageSize {
        file_len: 100,
        page_size: 4096
      })
    ));
  }

  #[test]
  fn open_rejects_garbage_header() {
    let db = TempDb::new();
    fs::write(&db.0, page(0xAB)).unwrap();
    assert!(matches!(db.open(), Err(PagerError::CorruptHeader)));
  }

  #[test]
  fn open_rejects_page_count_mismatch() {
    let db = TempDb::new();
    drop(db.open().unwrap());
    let file = File::options().write(true).open(&db.0).unwrap();
    file.set_len(2 * PAGE_SIZE).unwrap();
    assert!(matches!(db.open(), Err(PagerError::CorruptHeader)));
  }

  #[test]
  fn written_pages_persist_across_reopen() {
    let db = TempDb::new();
    {
      let mut pager = with_pages(&db, 2);
      pager.write_page(1, &page(0x11)).unwrap();
      pager.write_page(2, &page(0x22)).unwrap();
      pager.commit().unwrap();
    }
    let mut pager = db.open().unwrap();
    assert_eq!(pager.num_pages(), 3);
    assert_eq!(read(&mut pager, 1), page(0x11));
    assert_eq!(read(&mut pager, 2), page(0x22));
  }

  #[test]
  fn page_zero_cannot_be_written_or_freed() {
    let db = TempDb::new();
    let mut pager = db.open().unwrap();
    assert!(matches!(
      pager.write_page(0, &page(1)),
      Err(PagerError::ReservedPageZero)
    ));
    assert!(matches!(
      pager.free_page(0),
      Err(PagerError::ReservedPageZero)
    ));
  }

  #[test]
  fn out_of_bounds_access_is_rejected() {
    let db = TempDb::new();
    let mut pager = db.open().unwrap();
    for id in [1, u64::MAX] {
      let mut buf = page(0);
      assert!(matches!(
        pager.read_page(id, &mut buf),
        Err(PagerError::PageOutOfBounds { .. })
      ));
      assert!(matches!(
        pager.write_page(id, &buf),
        Err(PagerError::PageOutOfBounds { .. })
      ));
      assert!(matches!(
        pager.free_page(id),
        Err(PagerError::PageOutOfBounds { .. })
      ));
    }
    assert_eq!(db.len(), PAGE_SIZE);
  }

  #[test]
  fn allocate_extends_file_with_zeroed_pages() {
    let db = TempDb::new();
    let mut pager = with_pages(&db, 3);
    assert_eq!(pager.len(), 4 * PAGE_SIZE);
    assert_eq!(pager.header().page_count, 4);
    assert_eq!(read(&mut pager, 3), page(0));
    assert_eq!(db.len(), PAGE_SIZE, "the file only grows at checkpoint");

    pager.commit().unwrap();
    pager.checkpoint().unwrap();
    assert_eq!(db.len(), 4 * PAGE_SIZE);
    assert_eq!(read(&mut pager, 3), page(0));
  }

  #[test]
  fn freed_pages_are_reused_lifo_and_zeroed() {
    let db = TempDb::new();
    let mut pager = with_pages(&db, 3);
    pager.write_page(1, &page(0xAA)).unwrap();
    pager.write_page(3, &page(0xCC)).unwrap();
    pager.free_page(1).unwrap();
    pager.free_page(3).unwrap();

    for expected in [3, 1] {
      assert_eq!(pager.allocate_page().unwrap(), expected);
      assert_eq!(read(&mut pager, expected), page(0));
    }
    assert_eq!(pager.header().freelist_head, NO_PAGE);
    assert_eq!(pager.len(), 4 * PAGE_SIZE);
    assert_eq!(pager.allocate_page().unwrap(), 4);
  }

  #[test]
  fn freelist_persists_across_reopen() {
    let db = TempDb::new();
    {
      let mut pager = with_pages(&db, 3);
      pager.free_page(1).unwrap();
      pager.free_page(2).unwrap();
      pager.commit().unwrap();
    }
    let mut pager = db.open().unwrap();
    assert_eq!(pager.header().freelist_head, 2);
    assert_eq!(pager.allocate_page().unwrap(), 2);
    assert_eq!(pager.allocate_page().unwrap(), 1);
  }

  #[test]
  fn double_free_is_detected_anywhere_in_list() {
    let db = TempDb::new();
    let mut pager = with_pages(&db, 3);
    pager.free_page(1).unwrap();
    pager.free_page(2).unwrap();
    for id in [1, 2] {
      assert!(
        matches!(pager.free_page(id), Err(PagerError::DoubleFree { page_id }) if page_id == id)
      );
    }
    assert_eq!(pager.header().freelist_head, 2);
  }

  #[test]
  fn allocate_rejects_out_of_range_head() {
    let db = TempDb::new();
    let mut pager = db.open().unwrap();
    pager.header.freelist_head = 99;
    assert!(matches!(
      pager.allocate_page(),
      Err(PagerError::CorruptFreelist { page_id: 99 })
    ));
  }

  #[test]
  fn allocate_rejects_out_of_range_next() {
    let db = TempDb::new();
    let mut pager = with_pages(&db, 1);
    pager.free_page(1).unwrap();
    pager.write_page(1, &link(99)).unwrap();
    assert!(matches!(
      pager.allocate_page(),
      Err(PagerError::CorruptFreelist { page_id: 99 })
    ));
    assert_eq!(pager.header().freelist_head, 1);
  }

  #[test]
  fn free_detects_cycle() {
    let db = TempDb::new();
    let mut pager = with_pages(&db, 3);
    pager.free_page(1).unwrap();
    pager.free_page(2).unwrap();
    pager.write_page(1, &link(2)).unwrap(); // 2 -> 1 -> 2
    assert!(matches!(
      pager.free_page(3),
      Err(PagerError::CorruptFreelist { .. })
    ));
  }

  #[test]
  fn allocate_rejects_self_cycle() {
    let db = TempDb::new();
    let mut pager = with_pages(&db, 1);
    pager.free_page(1).unwrap();
    pager.write_page(1, &link(1)).unwrap();
    assert!(matches!(
      pager.allocate_page(),
      Err(PagerError::CorruptFreelist { page_id: 1 })
    ));
  }

  #[test]
  fn failed_extend_is_rolled_back() {
    let db = TempDb::new();
    let mut pager = db.open().unwrap();
    pager.header.version = 99;
    assert!(pager.allocate_page().is_err());
    assert_eq!(pager.header.page_count, 1);
    assert_eq!(pager.len(), PAGE_SIZE);
    assert_eq!(db.len(), PAGE_SIZE);
  }

  #[test]
  fn failed_reuse_and_free_restore_freelist_head() {
    let db = TempDb::new();
    let mut pager = with_pages(&db, 2);
    pager.free_page(1).unwrap();
    pager.header.version = 99;
    assert!(pager.allocate_page().is_err());
    assert_eq!(pager.header.freelist_head, 1);
    assert!(pager.free_page(2).is_err());
    assert_eq!(pager.header.freelist_head, 1);
  }

  #[test]
  fn io_error_converts_and_exposes_source() {
    let err = PagerError::from(io::Error::other("boom"));
    assert_eq!(err.to_string(), "I/O error: boom");
    assert!(err.source().is_some());
    assert!(PagerError::CorruptHeader.source().is_none());
  }

  fn wal_len(db: &TempDb) -> u64 {
    fs::metadata(Pager::wal_path(&db.0)).unwrap().len()
  }

  #[test]
  fn uncommitted_changes_are_discarded_on_reopen() {
    let db = TempDb::new();
    {
      let mut pager = db.open().unwrap();
      let id = pager.allocate_page().unwrap();
      pager.write_page(id, &page(0x55)).unwrap();
      pager.set_catalog_root(id).unwrap();
    }
    let pager = db.open().unwrap();
    assert_eq!(pager.num_pages(), 1);
    assert_eq!(pager.header().page_count, 1);
    assert_eq!(pager.header().catalog_root, NO_PAGE);
  }

  #[test]
  fn committed_changes_survive_a_crash_without_checkpoint() {
    let db = TempDb::new();
    {
      let mut pager = with_pages(&db, 2);
      pager.write_page(1, &page(0x11)).unwrap();
      pager.write_page(2, &page(0x22)).unwrap();
      pager.set_catalog_root(2).unwrap();
      pager.commit().unwrap();
      assert_eq!(db.len(), PAGE_SIZE, "nothing was checkpointed");
    }
    let mut pager = db.open().unwrap();
    assert_eq!(
      db.len(),
      3 * PAGE_SIZE,
      "recovery replays the log into the file"
    );
    assert_eq!(pager.header().catalog_root, 2);
    assert_eq!(read(&mut pager, 1), page(0x11));
    assert_eq!(read(&mut pager, 2), page(0x22));
  }

  #[test]
  fn only_the_committed_prefix_survives_a_crash() {
    let db = TempDb::new();
    {
      let mut pager = with_pages(&db, 1);
      pager.write_page(1, &page(0x11)).unwrap();
      pager.commit().unwrap();

      pager.write_page(1, &page(0x22)).unwrap();
      let extra = pager.allocate_page().unwrap();
      pager.write_page(extra, &page(0x33)).unwrap();
    }
    let mut pager = db.open().unwrap();
    assert_eq!(pager.num_pages(), 2);
    assert_eq!(read(&mut pager, 1), page(0x11));
  }

  #[test]
  fn rollback_restores_header_size_and_pages() {
    let db = TempDb::new();
    let mut pager = with_pages(&db, 1);
    pager.write_page(1, &page(0x11)).unwrap();
    pager.commit().unwrap();

    pager.write_page(1, &page(0x22)).unwrap();
    let extra = pager.allocate_page().unwrap();
    pager.set_catalog_root(extra).unwrap();
    pager.rollback().unwrap();

    assert_eq!(pager.num_pages(), 2);
    assert_eq!(pager.len(), 2 * PAGE_SIZE);
    assert_eq!(pager.header().page_count, 2);
    assert_eq!(pager.header().catalog_root, NO_PAGE);
    assert_eq!(read(&mut pager, 1), page(0x11));
    let mut buf = page(0);
    assert!(matches!(
      pager.read_page(extra, &mut buf),
      Err(PagerError::PageOutOfBounds { .. })
    ));
    assert_eq!(
      pager.allocate_page().unwrap(),
      extra,
      "the page id is handed out again"
    );
  }

  #[test]
  fn rollback_undoes_free_and_reuse() {
    let db = TempDb::new();
    let mut pager = with_pages(&db, 2);
    pager.free_page(1).unwrap();
    pager.commit().unwrap();

    assert_eq!(pager.allocate_page().unwrap(), 1);
    pager.free_page(2).unwrap();
    pager.rollback().unwrap();

    assert_eq!(pager.header().freelist_head, 1);
    assert_eq!(pager.allocate_page().unwrap(), 1);
    assert_eq!(pager.header().freelist_head, NO_PAGE);
  }

  #[test]
  fn commit_without_changes_logs_nothing() {
    let db = TempDb::new();
    let mut pager = with_pages(&db, 1);
    pager.commit().unwrap();
    let len = wal_len(&db);

    pager.commit().unwrap();
    assert_eq!(wal_len(&db), len);

    pager.set_catalog_root(1).unwrap();
    pager.commit().unwrap();
    assert!(wal_len(&db) > len);
  }

  #[test]
  fn checkpoint_moves_committed_pages_into_the_file() {
    let db = TempDb::new();
    let mut pager = with_pages(&db, 2);
    pager.write_page(2, &page(0x22)).unwrap();
    pager.commit().unwrap();
    pager.checkpoint().unwrap();

    let bytes = fs::read(&db.0).unwrap();
    assert_eq!(bytes.len() as u64, 3 * PAGE_SIZE);
    assert_eq!(bytes[2 * PAGE_SIZE_USIZE..], page(0x22));
    assert_eq!(read(&mut pager, 2), page(0x22));
  }

  #[test]
  fn checkpoint_refuses_uncommitted_frames() {
    let db = TempDb::new();
    let mut pager = with_pages(&db, 1);
    assert!(matches!(
      pager.checkpoint(),
      Err(PagerError::Wal(WalError::UncommittedFrames))
    ));
  }

  #[test]
  fn close_discards_uncommitted_work_and_empties_the_log() {
    let db = TempDb::new();
    {
      let mut pager = with_pages(&db, 1);
      pager.write_page(1, &page(0x11)).unwrap();
      pager.commit().unwrap();
      pager.write_page(1, &page(0x99)).unwrap();
      pager.close().unwrap();
    }
    assert_eq!(db.len(), 2 * PAGE_SIZE);
    let mut pager = db.open().unwrap();
    assert_eq!(read(&mut pager, 1), page(0x11));
  }

  #[test]
  fn many_commits_trigger_automatic_checkpoints() {
    let db = TempDb::new();
    let mut pager = with_pages(&db, 1);
    for i in 0..1200u32 {
      pager.write_page(1, &page(i as u8)).unwrap();
      pager.commit().unwrap();
    }
    assert!(
      db.len() > PAGE_SIZE,
      "the log must have been checkpointed into the file"
    );
    assert!(
      wal_len(&db) < 1100 * (PAGE_SIZE + 24),
      "the log must not grow without bound"
    );
    assert_eq!(read(&mut pager, 1), page(1199u32 as u8));
  }

  #[test]
  fn wal_errors_are_wrapped() {
    let err = PagerError::from(WalError::Poisoned);
    assert_eq!(err.to_string(), "WAL error: WAL is in a poisoned state");
    assert!(err.source().is_some());
  }
}
