use std::{collections::{BTreeSet, HashMap}, error::Error, fmt, fs::{self, File}, io, os::unix::fs::FileExt, path::Path};

use crate::storage::paging::pager::PAGE_SIZE_USIZE;

const WAL_MAGIC: &[u8; 8] = b"TINYWAL0";
const WAL_VERSION: u32 = 1;
const WAL_HEADER_LEN: usize = 32;
const FRAME_HEADER_LEN: usize = 24;
const FRAME_SIZE: usize = FRAME_HEADER_LEN + PAGE_SIZE_USIZE;
const CHECKPOINT_THRESHOLD: usize = 1000;

#[derive(Debug)]
pub enum WalError {
  Io(io::Error),
  BadMagic,
  CorruptHeader,
  UnsupportedVersion(u32),
  PageSizeMismatch,
  UncommittedFrames,
  Poisoned,
}

impl fmt::Display for WalError {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    match self {
      WalError::Io(error) => write!(f, "I/O error: {error}"),
      WalError::BadMagic => write!(f, "invalid WAL magic header"),
      WalError::CorruptHeader => write!(f, "corrupt WAL header"),
      WalError::UnsupportedVersion(version) => {
        write!(f, "unsupported WAL version: {version}")
      }
      WalError::PageSizeMismatch => write!(f, "WAL page size does not match pager"),
      WalError::UncommittedFrames => write!(f, "uncommitted frames in WAL"),
      WalError::Poisoned => write!(f, "WAL is in a poisoned state"),
    }
  }
}

impl Error for WalError {
  fn source(&self) -> Option<&(dyn Error + 'static)> {
    match self {
      WalError::Io(err) => Some(err),
      _ => None,
    }
  }
}

impl From<io::Error> for WalError {
  fn from(err: io::Error) -> Self {
    Self::Io(err)
  }
}

/*  WAL HEADER
 *
 *  0         4         8
 *  +---------+---------+
 *  |       magic       |
 *  +---------+---------+
 *  |   ver   |page_size|
 *  +---------+---------+
 *  |       salt        |
 *  +---------+---------+
 *  |     checksum      |
 *  +---------+---------+
 *  0         4         8
 */

/*  FRAME HEADER
 *
 *  0         4         8
 *  +---------+---------+
 *  |      page_id      |
 *  +---------+---------+
 *  |    commit_size    |
 *  +---------+---------+
 *  |     checksum      |
 *  +---------+---------+
 *  0         4         8
 */
struct FrameHeader {
  page_id: u64,     // 00..08 (8 bytes)
  commit_size: u64, // 08..16 (8 bytes)
  checksum: u64,    // 16..24 (8 bytes)
}

pub struct Wal {
  file: File,
  salt: u64,
  index: HashMap<u64, u32>,
  frame_count: u32,
  committed_frames: u32,
  last_checksum: u64,
  committed_checksum: u64,
  committed_db_size: u64,
  pending_undo: Vec<(u64, Option<u32>)>,
  poisoned: bool,
}

pub type Result<T> = std::result::Result<T, WalError>;

impl Wal {
  const CRC64_POLY: u64 = 0x42F0_E1EB_A9EA_3693;

  const fn crc64_table() -> [u64; 256] {
    let mut table = [0u64; 256];
    let mut i = 0usize;
    while i < 256 {
      let mut crc = (i as u64) << 56;
      let mut bit = 0;
      while bit < 8 {
        if (crc & 0x8000_0000_0000_0000) != 0 {
          crc = (crc << 1) ^ Self::CRC64_POLY;
        } else {
          crc <<= 1;
        }
        bit += 1;
      }
      table[i] = crc;
      i += 1;
    }
    table
  }

  fn hash64(seed: u64, bytes: &[u8]) -> u64 {
    static TABLE: [u64; 256] = Wal::crc64_table();

    let mut crc = !seed;
    for &b in bytes {
      let idx = (((crc >> 56) ^ (b as u64)) & 0xFF) as usize;
      crc = TABLE[idx] ^ (crc << 8);
    }
    !crc
  }

  fn seed_checksum(salt: u64) -> u64 {
    Self::hash64(salt, WAL_MAGIC)
  }

  fn chain_checksum(prev: u64, page_id: u64, commit_size: u64, data: &[u8]) -> u64 {
    let h = Self::hash64(prev, &page_id.to_le_bytes());
    let h = Self::hash64(h, &commit_size.to_le_bytes());

    Self::hash64(h, data)
  }

  fn frame_offset(n: u32) -> u64 {
    let header = WAL_HEADER_LEN as u64;
    let frame_sz = FRAME_SIZE as u64;

    header + (n as u64) * frame_sz
  }

  fn random_salt() -> u64 {
    use std::collections::hash_map::RandomState;
    use std::hash::{BuildHasher, Hasher};
    let mut hasher = RandomState::new().build_hasher();
    hasher.write_u64(0x9E37_79B9_7F4A_7C15);
    hasher.finish()
  }

  fn sync_parent_dir(path: &Path) -> Result<()> {
    let dir_path = match path.parent() {
      Some(p) if !p.as_os_str().is_empty() => p,
      _ => Path::new("."),
    };
    let dir = File::open(dir_path)?;
    dir.sync_all()?;
    Ok(())
  }

  fn init_generation(&mut self, salt: u64) -> Result<()> {
    let page_size: u32 = PAGE_SIZE_USIZE
      .try_into()
      .expect("page size exceeds u32::MAX");

    let mut header = Vec::with_capacity(WAL_HEADER_LEN);
    header.extend_from_slice(WAL_MAGIC);
    header.extend_from_slice(&WAL_VERSION.to_le_bytes());
    header.extend_from_slice(&page_size.to_le_bytes());
    header.extend_from_slice(&salt.to_le_bytes());

    let header_checksum = Self::hash64(0, &header);
    header.extend_from_slice(&header_checksum.to_le_bytes());
    debug_assert_eq!(header.len(), WAL_HEADER_LEN);

    self.file.set_len(0)?;
    self.file.write_all_at(&header, 0)?;
    self.file.sync_all()?;

    let initial_chain = Self::seed_checksum(salt);
    self.salt = salt;
    self.index.clear();
    self.frame_count = 0;
    self.committed_frames = 0;
    self.last_checksum = initial_chain;
    self.committed_checksum = initial_chain;
    self.committed_db_size = 0;
    self.pending_undo.clear();
    self.poisoned = false;

    Ok(())
  }

  fn read_frame(&self, n: u32, prev: u64) -> Result<Option<FrameHeader>> {
    let offset = Self::frame_offset(n);
    let mut buf = vec![0u8; FRAME_SIZE];
    match self.file.read_exact_at(&mut buf, offset) {
      Ok(()) => {}
      Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
      Err(e) => return Err(e.into()),
    }

    let h = FrameHeader {
      page_id: u64::from_le_bytes(buf[0..8].try_into().unwrap()),
      commit_size: u64::from_le_bytes(buf[8..16].try_into().unwrap()),
      checksum: u64::from_le_bytes(buf[16..24].try_into().unwrap()),
    };

    if Self::chain_checksum(prev, h.page_id, h.commit_size, &buf[FRAME_HEADER_LEN..])
      != h.checksum
    {
      return Ok(None);
    }

    Ok(Some(h))
  }

  fn read_frame_data(&self, n: u32, out: &mut [u8; PAGE_SIZE_USIZE]) -> Result<()> {
    let offset = Self::frame_offset(n);
    self.file
      .read_exact_at(out, offset + FRAME_HEADER_LEN as u64)?;

    Ok(())
  }

  pub fn open(path: impl AsRef<Path>, db: &File) -> Result<Self> {
    let path = path.as_ref();
    let existed = fs::metadata(path).is_ok();
    let file = File::options()
      .read(true)
      .write(true)
      .create(true)
      .truncate(false)
      .open(path)?;

    if !existed {
      Self::sync_parent_dir(path)?;
    }

    let mut wal = Self {
      file,
      salt: 0,
      index: HashMap::new(),
      frame_count: 0,
      committed_frames: 0,
      last_checksum: 0,
      committed_checksum: 0,
      committed_db_size: 0,
      pending_undo: Vec::new(),
      poisoned: false,
    };

    let mut buf = [0u8; WAL_HEADER_LEN];
    let torn_header = match wal.file.read_exact_at(&mut buf, 0) {
      Ok(()) => false,
      Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => true,
      Err(e) => return Err(e.into()),
    };

    if torn_header {
      wal.init_generation(Self::random_salt())?;
    } else {
      if &buf[0..8] != WAL_MAGIC {
        return Err(WalError::BadMagic);
      }
      let version = u32::from_le_bytes(buf[8..12].try_into().unwrap());
      if version != WAL_VERSION {
        return Err(WalError::UnsupportedVersion(version));
      }
      let page_size = u32::from_le_bytes(buf[12..16].try_into().unwrap());
      if page_size as usize != PAGE_SIZE_USIZE {
        return Err(WalError::PageSizeMismatch);
      }
      let salt = u64::from_le_bytes(buf[16..24].try_into().unwrap());
      let stored_csum = u64::from_le_bytes(buf[24..32].try_into().unwrap());
      if stored_csum != Self::hash64(0, &buf[0..24]) {
        if wal.file.metadata()?.len() > WAL_HEADER_LEN as u64 {
          return Err(WalError::CorruptHeader);
        }
        wal.init_generation(Self::random_salt())?;
      } else {
        let seed = Self::seed_checksum(salt);
        wal.salt = salt;
        wal.last_checksum = seed;
        wal.committed_checksum = seed;
      }
    }
    wal.recover(db)?;

    Ok(wal)
  }

  fn recover(&mut self, db: &File) -> Result<()> {
    let file_len = self.file.metadata()?.len();
    let max_frames = if file_len <= WAL_HEADER_LEN as u64 {
      0
    } else {
      ((file_len - WAL_HEADER_LEN as u64) / FRAME_SIZE as u64) as u32
    };

    let mut prev = Self::seed_checksum(self.salt);
    let mut committed_map: HashMap<u64, u32> = HashMap::new();
    let mut staged_map: HashMap<u64, u32> = HashMap::new();
    let mut n = 0u32;

    while n < max_frames {
      let Some(h) = self.read_frame(n, prev)? else {
        break;
      };

      prev = h.checksum;
      staged_map.insert(h.page_id, n);
      n += 1;

      if h.commit_size != 0 {
        for (pid, frame_idx) in staged_map.drain() {
          committed_map.insert(pid, frame_idx);
        }
        self.committed_frames = n;
        self.committed_checksum = prev;
        self.committed_db_size = h.commit_size;
      }
    }

    self.index = committed_map;
    self.frame_count = self.committed_frames;
    self.last_checksum = self.committed_checksum;
    self.pending_undo.clear();

    let valid_end = Self::frame_offset(self.committed_frames);
    self.file.set_len(valid_end)?;

    if self.committed_frames > 0 {
      self.checkpoint(db)?;
    }

    Ok(())
  }

  pub fn read_page(&self, page_id: u64, out: &mut [u8; PAGE_SIZE_USIZE]) -> Result<bool> {
    let Some(&frame_idx) = self.index.get(&page_id) else {
      return Ok(false);
    };
    self.read_frame_data(frame_idx, out)?;

    Ok(true)
  }

  fn write_frame(
    &mut self,
    page_id: u64,
    data: &[u8; PAGE_SIZE_USIZE],
    commit_size: u64,
  ) -> Result<()> {
    if self.poisoned {
      return Err(WalError::Poisoned);
    }

    let n = self.frame_count;
    let offset = Self::frame_offset(n);
    let cs = Self::chain_checksum(self.last_checksum, page_id, commit_size, data);

    let mut buf = Vec::with_capacity(FRAME_SIZE);
    buf.extend_from_slice(&page_id.to_le_bytes());
    buf.extend_from_slice(&commit_size.to_le_bytes());
    buf.extend_from_slice(&cs.to_le_bytes());
    buf.extend_from_slice(data);

    self.file.write_all_at(&buf, offset)?;

    let prev_entry = self.index.insert(page_id, n);
    self.pending_undo.push((page_id, prev_entry));
    self.frame_count = n + 1;
    self.last_checksum = cs;

    Ok(())
  }

  pub fn append_frame(&mut self, page_id: u64, data: &[u8; PAGE_SIZE_USIZE]) -> Result<()> {
    self.write_frame(page_id, data, 0)
  }

  pub fn commit(&mut self, header_page: &[u8; PAGE_SIZE_USIZE], db_size: u64) -> Result<()> {
    if db_size == 0 {
      return Err(WalError::Io(io::Error::new(
        io::ErrorKind::InvalidInput,
        "commit db_size must be non-zero",
      )));
    }

    self.write_frame(0, header_page, db_size)?;

    if let Err(e) = self.file.sync_all() {
      self.poisoned = true;
      return Err(WalError::Io(e));
    }

    self.committed_frames = self.frame_count;
    self.committed_checksum = self.last_checksum;
    self.committed_db_size = db_size;
    self.pending_undo.clear();

    Ok(())
  }

  pub fn rollback(&mut self) -> Result<()> {
    for (page_id, old) in self.pending_undo.drain(..).rev() {
      match old {
        Some(frame) => {
          self.index.insert(page_id, frame);
        }
        None => {
          self.index.remove(&page_id);
        }
      }
    }

    self.frame_count = self.committed_frames;
    self.last_checksum = self.committed_checksum;
    let valid_end = Self::frame_offset(self.committed_frames);
    self.file.set_len(valid_end)?;

    Ok(())
  }

  pub fn is_clean(&self) -> bool {
    self.frame_count == self.committed_frames
  }

  pub fn needs_checkpoint(&self) -> bool {
    self.is_clean() && (self.committed_frames as usize) >= CHECKPOINT_THRESHOLD
  }

  pub fn checkpoint(&mut self, db: &File) -> Result<()> {
    if self.poisoned {
      return Err(WalError::Poisoned);
    }
    if !self.is_clean() {
      return Err(WalError::UncommittedFrames);
    }
    if self.committed_frames == 0 {
      return Ok(());
    }

    let mut buf = [0u8; PAGE_SIZE_USIZE];

    let page_ids: BTreeSet<u64> = self.index.keys().copied().collect();
    for page_id in page_ids {
      let frame_idx = self.index[&page_id];
      self.read_frame_data(frame_idx, &mut buf)?;
      db.write_all_at(&buf, page_id * PAGE_SIZE_USIZE as u64)?;
    }

    db.set_len(self.committed_db_size * PAGE_SIZE_USIZE as u64)?;
    if let Err(err) = db.sync_all() {
      self.poisoned = true;
      return Err(WalError::Io(err));
    }

    let next_salt = self.salt.wrapping_add(1);
    self.init_generation(next_salt)?;

    Ok(())
  }

  pub fn close(&mut self, db: &File) -> Result<()> {
    if !self.is_clean() {
      self.rollback()?;
    }
    self.checkpoint(db)?;
    Ok(())
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use std::sync::atomic::{AtomicUsize, Ordering};

  static COUNTER: AtomicUsize = AtomicUsize::new(0);

  struct TempDir(std::path::PathBuf);

  impl TempDir {
    fn new() -> Self {
      let id = COUNTER.fetch_add(1, Ordering::SeqCst);
      let p =
        std::env::temp_dir().join(format!("tinywal-test-{}-{}", std::process::id(), id));
      fs::create_dir_all(&p).unwrap();
      TempDir(p)
    }
    fn path(&self, name: &str) -> std::path::PathBuf {
      self.0.join(name)
    }
  }

  impl Drop for TempDir {
    fn drop(&mut self) {
      let _ = fs::remove_dir_all(&self.0);
    }
  }

  struct Fixture {
    dir: TempDir,
    db: File,
  }

  impl Fixture {
    fn new() -> Self {
      let dir = TempDir::new();
      let db = File::options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(true)
        .open(dir.path("test.db"))
        .unwrap();
      Fixture { dir, db }
    }
    fn wal_path(&self) -> std::path::PathBuf {
      self.dir.path("test.wal")
    }
    fn open(&self) -> Wal {
      Wal::open(self.wal_path(), &self.db).unwrap()
    }
    fn wal_len(&self) -> u64 {
      fs::metadata(self.wal_path()).unwrap().len()
    }
  }

  fn page(fill: u8) -> [u8; PAGE_SIZE_USIZE] {
    [fill; PAGE_SIZE_USIZE]
  }

  fn read_db_page(db: &File, id: u64) -> [u8; PAGE_SIZE_USIZE] {
    let mut buf = [0u8; PAGE_SIZE_USIZE];
    db.read_exact_at(&mut buf, id * PAGE_SIZE_USIZE as u64)
      .unwrap();
    buf
  }

  fn db_len(db: &File) -> u64 {
    db.metadata().unwrap().len()
  }

  fn make_header(magic: &[u8; 8], version: u32, page_size: u32, salt: u64) -> Vec<u8> {
    let mut h = Vec::new();
    h.extend_from_slice(magic);
    h.extend_from_slice(&version.to_le_bytes());
    h.extend_from_slice(&page_size.to_le_bytes());
    h.extend_from_slice(&salt.to_le_bytes());
    let cs = Wal::hash64(0, &h);
    h.extend_from_slice(&cs.to_le_bytes());
    h
  }

  fn good_header() -> Vec<u8> {
    make_header(WAL_MAGIC, WAL_VERSION, PAGE_SIZE_USIZE as u32, 42)
  }

  fn commit_tx(wal: &mut Wal, pages: &[(u64, u8)], header_fill: u8, db_size: u64) {
    for &(id, fill) in pages {
      wal.append_frame(id, &page(fill)).unwrap();
    }
    wal.commit(&page(header_fill), db_size).unwrap();
  }

  fn corrupt_byte(path: &Path, offset: u64) {
    let f = File::options().read(true).write(true).open(path).unwrap();
    let mut b = [0u8; 1];
    f.read_exact_at(&mut b, offset).unwrap();
    b[0] = b[0].wrapping_add(1);
    f.write_all_at(&b, offset).unwrap();
  }

  #[test]
  fn hash64_is_deterministic_and_seed_sensitive() {
    assert_eq!(Wal::hash64(1, b"abc"), Wal::hash64(1, b"abc"));
    assert_ne!(Wal::hash64(1, b"abc"), Wal::hash64(2, b"abc"));
    assert_ne!(Wal::hash64(1, b"abc"), Wal::hash64(1, b"abd"));
  }

  #[test]
  fn chain_checksum_depends_on_every_input() {
    let data = page(7);
    let base = Wal::chain_checksum(1, 2, 3, &data);
    assert_eq!(base, Wal::chain_checksum(1, 2, 3, &data));
    assert_ne!(base, Wal::chain_checksum(9, 2, 3, &data));
    assert_ne!(base, Wal::chain_checksum(1, 9, 3, &data));
    assert_ne!(base, Wal::chain_checksum(1, 2, 9, &data));
    assert_ne!(base, Wal::chain_checksum(1, 2, 3, &page(8)));
  }

  #[test]
  fn frame_offset_math() {
    assert_eq!(Wal::frame_offset(0), WAL_HEADER_LEN as u64);
    assert_eq!(
      Wal::frame_offset(3),
      WAL_HEADER_LEN as u64 + 3 * FRAME_SIZE as u64
    );
  }

  #[test]
  fn seed_checksum_depends_on_salt() {
    assert_ne!(Wal::seed_checksum(1), Wal::seed_checksum(2));
  }

  #[test]
  fn error_display_and_source() {
    assert_eq!(WalError::BadMagic.to_string(), "invalid WAL magic header");
    assert_eq!(WalError::CorruptHeader.to_string(), "corrupt WAL header");
    assert_eq!(
      WalError::UnsupportedVersion(7).to_string(),
      "unsupported WAL version: 7"
    );
    assert!(WalError::Poisoned.source().is_none());
    let io_err = WalError::from(io::Error::other("boom"));
    assert!(io_err.to_string().contains("boom"));
    assert!(io_err.source().is_some());
  }

  #[test]
  fn open_creates_fresh_wal_with_valid_header() {
    let fx = Fixture::new();
    let wal = fx.open();

    assert_eq!(fx.wal_len(), WAL_HEADER_LEN as u64);
    assert!(wal.is_clean());
    assert_eq!(wal.frame_count, 0);

    let bytes = fs::read(fx.wal_path()).unwrap();
    assert_eq!(&bytes[0..8], WAL_MAGIC);
    assert_eq!(
      u32::from_le_bytes(bytes[8..12].try_into().unwrap()),
      WAL_VERSION
    );
    assert_eq!(
      u32::from_le_bytes(bytes[12..16].try_into().unwrap()) as usize,
      PAGE_SIZE_USIZE
    );
    let stored = u64::from_le_bytes(bytes[24..32].try_into().unwrap());
    assert_eq!(stored, Wal::hash64(0, &bytes[0..24]));
  }

  #[test]
  fn open_reinitializes_torn_header() {
    let fx = Fixture::new();
    fs::write(fx.wal_path(), &good_header()[..10]).unwrap();
    let wal = fx.open();
    assert!(wal.is_clean());
    assert_eq!(fx.wal_len(), WAL_HEADER_LEN as u64);
  }

  #[test]
  fn open_rejects_bad_magic() {
    let fx = Fixture::new();
    fs::write(
      fx.wal_path(),
      make_header(b"NOTAWAL!", WAL_VERSION, PAGE_SIZE_USIZE as u32, 1),
    )
      .unwrap();
    assert!(matches!(
      Wal::open(fx.wal_path(), &fx.db),
      Err(WalError::BadMagic)
    ));
  }

  #[test]
  fn open_rejects_unsupported_version() {
    let fx = Fixture::new();
    fs::write(
      fx.wal_path(),
      make_header(WAL_MAGIC, 99, PAGE_SIZE_USIZE as u32, 1),
    )
      .unwrap();
    assert!(matches!(
      Wal::open(fx.wal_path(), &fx.db),
      Err(WalError::UnsupportedVersion(99))
    ));
  }

  #[test]
  fn open_rejects_page_size_mismatch() {
    let fx = Fixture::new();
    fs::write(
      fx.wal_path(),
      make_header(WAL_MAGIC, WAL_VERSION, PAGE_SIZE_USIZE as u32 * 2, 1),
    )
      .unwrap();
    assert!(matches!(
      Wal::open(fx.wal_path(), &fx.db),
      Err(WalError::PageSizeMismatch)
    ));
  }

  #[test]
  fn open_corrupt_header_without_frames_reinitializes() {
    let fx = Fixture::new();
    let mut h = good_header();
    h[31] ^= 0xFF;
    fs::write(fx.wal_path(), &h).unwrap();
    let wal = fx.open();
    assert!(wal.is_clean());
    let bytes = fs::read(fx.wal_path()).unwrap();
    assert_eq!(
      u64::from_le_bytes(bytes[24..32].try_into().unwrap()),
      Wal::hash64(0, &bytes[0..24])
    );
  }

  #[test]
  fn open_corrupt_header_with_frames_is_an_error() {
    let fx = Fixture::new();
    let mut h = good_header();
    h[31] ^= 0xFF;
    h.extend_from_slice(&vec![0u8; FRAME_SIZE]);
    fs::write(fx.wal_path(), &h).unwrap();
    assert!(matches!(
      Wal::open(fx.wal_path(), &fx.db),
      Err(WalError::CorruptHeader)
    ));
  }

  #[test]
  fn read_page_returns_false_for_unknown_page() {
    let fx = Fixture::new();
    let wal = fx.open();
    let mut out = page(0);
    assert!(!wal.read_page(5, &mut out).unwrap());
  }

  #[test]
  fn appended_frames_are_readable_before_commit() {
    let fx = Fixture::new();
    let mut wal = fx.open();
    wal.append_frame(3, &page(0xAB)).unwrap();

    assert!(!wal.is_clean());
    let mut out = page(0);
    assert!(wal.read_page(3, &mut out).unwrap());
    assert_eq!(out, page(0xAB));
  }

  #[test]
  fn latest_frame_wins_for_same_page() {
    let fx = Fixture::new();
    let mut wal = fx.open();
    wal.append_frame(2, &page(1)).unwrap();
    wal.append_frame(2, &page(2)).unwrap();
    let mut out = page(0);
    assert!(wal.read_page(2, &mut out).unwrap());
    assert_eq!(out, page(2));
  }

  #[test]
  fn commit_makes_wal_clean_and_readable() {
    let fx = Fixture::new();
    let mut wal = fx.open();
    commit_tx(&mut wal, &[(1, 0x11), (2, 0x22)], 0x99, 3);

    assert!(wal.is_clean());
    assert_eq!(wal.committed_frames, 3);
    assert_eq!(wal.committed_db_size, 3);
    assert_eq!(fx.wal_len(), Wal::frame_offset(3));

    let mut out = page(0);
    assert!(wal.read_page(0, &mut out).unwrap());
    assert_eq!(out, page(0x99));
    assert!(wal.read_page(1, &mut out).unwrap());
    assert_eq!(out, page(0x11));
    assert!(wal.read_page(2, &mut out).unwrap());
    assert_eq!(out, page(0x22));
  }

  #[test]
  fn commit_rejects_zero_db_size() {
    let fx = Fixture::new();
    let mut wal = fx.open();
    let err = wal.commit(&page(1), 0).unwrap_err();
    assert!(matches!(err, WalError::Io(ref e) if e.kind() == io::ErrorKind::InvalidInput));
    assert_eq!(wal.frame_count, 0);
  }

  #[test]
  fn rollback_discards_uncommitted_new_pages() {
    let fx = Fixture::new();
    let mut wal = fx.open();
    wal.append_frame(4, &page(1)).unwrap();
    wal.append_frame(5, &page(2)).unwrap();
    wal.rollback().unwrap();

    assert!(wal.is_clean());
    assert_eq!(fx.wal_len(), Wal::frame_offset(0));
    let mut out = page(0);
    assert!(!wal.read_page(4, &mut out).unwrap());
    assert!(!wal.read_page(5, &mut out).unwrap());
  }

  #[test]
  fn rollback_restores_previous_committed_version() {
    let fx = Fixture::new();
    let mut wal = fx.open();
    commit_tx(&mut wal, &[(1, 0x01)], 0x10, 2);

    wal.append_frame(1, &page(0x02)).unwrap();
    wal.append_frame(2, &page(0x03)).unwrap();
    wal.rollback().unwrap();

    assert_eq!(fx.wal_len(), Wal::frame_offset(2));
    let mut out = page(0);
    assert!(wal.read_page(1, &mut out).unwrap());
    assert_eq!(out, page(0x01));
    assert!(!wal.read_page(2, &mut out).unwrap());
  }

  #[test]
  fn can_write_again_after_rollback() {
    let fx = Fixture::new();
    let mut wal = fx.open();
    commit_tx(&mut wal, &[(1, 1)], 2, 2);
    wal.append_frame(1, &page(9)).unwrap();
    wal.rollback().unwrap();
    commit_tx(&mut wal, &[(1, 7)], 8, 2);

    let mut out = page(0);
    assert!(wal.read_page(1, &mut out).unwrap());
    assert_eq!(out, page(7));
  }

  #[test]
  fn checkpoint_on_empty_wal_is_noop() {
    let fx = Fixture::new();
    let mut wal = fx.open();
    let salt = wal.salt;
    wal.checkpoint(&fx.db).unwrap();
    assert_eq!(wal.salt, salt);
  }

  #[test]
  fn checkpoint_rejects_uncommitted_frames() {
    let fx = Fixture::new();
    let mut wal = fx.open();
    wal.append_frame(1, &page(1)).unwrap();
    assert!(matches!(
      wal.checkpoint(&fx.db),
      Err(WalError::UncommittedFrames)
    ));
  }

  #[test]
  fn checkpoint_copies_pages_to_db_and_resets_wal() {
    let fx = Fixture::new();
    let mut wal = fx.open();
    commit_tx(&mut wal, &[(1, 0x11), (2, 0x22)], 0x99, 3);
    let old_salt = wal.salt;

    wal.checkpoint(&fx.db).unwrap();

    assert_eq!(read_db_page(&fx.db, 0), page(0x99));
    assert_eq!(read_db_page(&fx.db, 1), page(0x11));
    assert_eq!(read_db_page(&fx.db, 2), page(0x22));
    assert_eq!(db_len(&fx.db), 3 * PAGE_SIZE_USIZE as u64);

    assert!(wal.is_clean());
    assert_eq!(wal.frame_count, 0);
    assert_eq!(wal.salt, old_salt.wrapping_add(1));
    assert_eq!(fx.wal_len(), WAL_HEADER_LEN as u64);
    let mut out = page(0);
    assert!(!wal.read_page(1, &mut out).unwrap());
  }

  #[test]
  fn checkpoint_uses_latest_version_of_each_page() {
    let fx = Fixture::new();
    let mut wal = fx.open();
    commit_tx(&mut wal, &[(1, 0x01)], 0x10, 2);
    commit_tx(&mut wal, &[(1, 0x02)], 0x20, 2);
    wal.checkpoint(&fx.db).unwrap();

    assert_eq!(read_db_page(&fx.db, 0), page(0x20));
    assert_eq!(read_db_page(&fx.db, 1), page(0x02));
  }

  #[test]
  fn checkpoint_truncates_db_to_committed_size() {
    let fx = Fixture::new();
    fx.db.set_len(10 * PAGE_SIZE_USIZE as u64).unwrap();
    let mut wal = fx.open();
    commit_tx(&mut wal, &[(1, 1)], 2, 2);
    wal.checkpoint(&fx.db).unwrap();
    assert_eq!(db_len(&fx.db), 2 * PAGE_SIZE_USIZE as u64);
  }

  #[test]
  fn wal_is_usable_after_checkpoint() {
    let fx = Fixture::new();
    let mut wal = fx.open();
    commit_tx(&mut wal, &[(1, 1)], 2, 2);
    wal.checkpoint(&fx.db).unwrap();

    commit_tx(&mut wal, &[(1, 5)], 6, 2);
    let mut out = page(0);
    assert!(wal.read_page(1, &mut out).unwrap());
    assert_eq!(out, page(5));
    wal.checkpoint(&fx.db).unwrap();
    assert_eq!(read_db_page(&fx.db, 1), page(5));
  }

  #[test]
  fn needs_checkpoint_respects_threshold_and_cleanliness() {
    let fx = Fixture::new();
    let mut wal = fx.open();
    assert!(!wal.needs_checkpoint());

    for i in 0..(CHECKPOINT_THRESHOLD - 1) {
      wal.append_frame(1 + (i as u64 % 5), &page(i as u8))
        .unwrap();
    }
    wal.commit(&page(1), 6).unwrap();
    assert_eq!(wal.committed_frames as usize, CHECKPOINT_THRESHOLD);
    assert!(wal.needs_checkpoint());

    wal.append_frame(1, &page(0)).unwrap();
    assert!(!wal.needs_checkpoint());
  }

  #[test]
  fn poisoned_wal_rejects_writes_and_checkpoints() {
    let fx = Fixture::new();
    let mut wal = fx.open();
    commit_tx(&mut wal, &[(1, 1)], 2, 2);
    wal.poisoned = true;

    assert!(matches!(
      wal.append_frame(1, &page(2)),
      Err(WalError::Poisoned)
    ));
    assert!(matches!(wal.commit(&page(2), 2), Err(WalError::Poisoned)));
    assert!(matches!(wal.checkpoint(&fx.db), Err(WalError::Poisoned)));
  }

  #[test]
  fn reopen_recovers_committed_transactions_into_db() {
    let fx = Fixture::new();
    {
      let mut wal = fx.open();
      commit_tx(&mut wal, &[(1, 0x11), (2, 0x22)], 0x99, 3);
    }
    let wal = fx.open();

    assert_eq!(read_db_page(&fx.db, 0), page(0x99));
    assert_eq!(read_db_page(&fx.db, 1), page(0x11));
    assert_eq!(read_db_page(&fx.db, 2), page(0x22));
    assert_eq!(db_len(&fx.db), 3 * PAGE_SIZE_USIZE as u64);
    assert!(wal.is_clean());
    assert_eq!(fx.wal_len(), WAL_HEADER_LEN as u64);
  }

  #[test]
  fn recovery_discards_uncommitted_tail() {
    let fx = Fixture::new();
    {
      let mut wal = fx.open();
      commit_tx(&mut wal, &[(1, 0x11)], 0x10, 2);
      wal.append_frame(1, &page(0xEE)).unwrap();
      wal.append_frame(2, &page(0xEF)).unwrap();
    }
    let _wal = fx.open();

    assert_eq!(read_db_page(&fx.db, 1), page(0x11));
    assert_eq!(db_len(&fx.db), 2 * PAGE_SIZE_USIZE as u64);
  }

  #[test]
  fn recovery_ignores_partial_trailing_frame() {
    let fx = Fixture::new();
    {
      let mut wal = fx.open();
      commit_tx(&mut wal, &[(1, 0x11)], 0x10, 2);
    }
    let f = File::options().write(true).open(fx.wal_path()).unwrap();
    let end = fx.wal_len();
    f.write_all_at(&[0xAA; 100], end).unwrap();
    drop(f);

    let _wal = fx.open();
    assert_eq!(read_db_page(&fx.db, 1), page(0x11));
    assert_eq!(read_db_page(&fx.db, 0), page(0x10));
  }

  #[test]
  fn recovery_stops_at_corrupt_frame_and_keeps_earlier_commits() {
    let fx = Fixture::new();
    {
      let mut wal = fx.open();
      commit_tx(&mut wal, &[(1, 0x01)], 0x10, 2);
      commit_tx(&mut wal, &[(1, 0x02)], 0x20, 2);
    }
    corrupt_byte(
      &fx.wal_path(),
      Wal::frame_offset(2) + FRAME_HEADER_LEN as u64 + 10,
    );

    let _wal = fx.open();
    assert_eq!(read_db_page(&fx.db, 1), page(0x01));
    assert_eq!(read_db_page(&fx.db, 0), page(0x10));
  }

  #[test]
  fn recovery_drops_whole_transaction_if_commit_frame_is_corrupt() {
    let fx = Fixture::new();
    {
      let mut wal = fx.open();
      commit_tx(&mut wal, &[(1, 0x01)], 0x10, 2);
      commit_tx(&mut wal, &[(1, 0x02)], 0x20, 2);
    }
    corrupt_byte(
      &fx.wal_path(),
      Wal::frame_offset(3) + FRAME_HEADER_LEN as u64 + 10,
    );

    let _wal = fx.open();
    assert_eq!(read_db_page(&fx.db, 1), page(0x01));
    assert_eq!(read_db_page(&fx.db, 0), page(0x10));
  }

  #[test]
  fn recovery_rejects_frames_from_old_generation_after_salt_change() {
    let fx = Fixture::new();
    let stale_frames;
    {
      let mut wal = fx.open();
      commit_tx(&mut wal, &[(1, 0x01)], 0x10, 2);
      stale_frames = fs::read(fx.wal_path()).unwrap()[WAL_HEADER_LEN..].to_vec();
      wal.checkpoint(&fx.db).unwrap();
    }
    let mut bytes = fs::read(fx.wal_path()).unwrap();
    bytes.extend_from_slice(&stale_frames);
    fs::write(fx.wal_path(), &bytes).unwrap();
    fx.db
      .write_all_at(&page(0x77), PAGE_SIZE_USIZE as u64)
      .unwrap();

    let _wal = fx.open();
    assert_eq!(read_db_page(&fx.db, 1), page(0x77));
  }

  #[test]
  fn close_rolls_back_uncommitted_and_checkpoints_committed() {
    let fx = Fixture::new();
    let mut wal = fx.open();
    commit_tx(&mut wal, &[(1, 0x11)], 0x10, 2);
    wal.append_frame(1, &page(0xEE)).unwrap();
    wal.close(&fx.db).unwrap();

    assert_eq!(read_db_page(&fx.db, 1), page(0x11));
    assert_eq!(read_db_page(&fx.db, 0), page(0x10));
    assert_eq!(fx.wal_len(), WAL_HEADER_LEN as u64);
  }

  #[test]
  fn close_on_clean_empty_wal_succeeds() {
    let fx = Fixture::new();
    let mut wal = fx.open();
    wal.close(&fx.db).unwrap();
  }

  #[test]
  fn recovery_is_idempotent_after_crash_during_checkpoint() {
    let fx = Fixture::new();
    let pre_checkpoint_wal;
    {
      let mut wal = fx.open();
      commit_tx(&mut wal, &[(1, 0x11), (2, 0x22)], 0x99, 3);
      commit_tx(&mut wal, &[(1, 0x33)], 0x77, 3);
      pre_checkpoint_wal = fs::read(fx.wal_path()).unwrap();

      wal.checkpoint(&fx.db).unwrap();
    }

    fs::write(fx.wal_path(), &pre_checkpoint_wal).unwrap();

    let wal = fx.open();
    assert_eq!(read_db_page(&fx.db, 0), page(0x77));
    assert_eq!(read_db_page(&fx.db, 1), page(0x33));
    assert_eq!(read_db_page(&fx.db, 2), page(0x22));
    assert_eq!(db_len(&fx.db), 3 * PAGE_SIZE_USIZE as u64);
    assert!(wal.is_clean());
    assert_eq!(fx.wal_len(), WAL_HEADER_LEN as u64);
  }
}
