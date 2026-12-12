use std::{collections::{BTreeSet, HashMap}, error::Error, fmt, fs::{self, File}, io, os::unix::fs::FileExt, path::Path};

use crate::storage::paging::pager::PAGE_SIZE_USIZE;

const WAL_MAGIC: &[u8; 8] = b"TINYWAL0";
const WAL_VERSION: u32 = 1;
const WAL_HEADER_LEN: usize  = 32;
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
  page_id: u64,      // 00..08 (8 bytes)
  commit_size: u64,  // 08..16 (8 bytes)
  checksum: u64,     // 16..24 (8 bytes)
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
      checksum: u64::from_le_bytes(buf[16..24].try_into().unwrap())
    };

    if Self::chain_checksum(prev, h.page_id, h.commit_size, &buf[FRAME_HEADER_LEN..]) != h.checksum {
      return Ok(None);
    }

    Ok(Some(h))
  }

  fn read_frame_data(&self, n: u32, out: &mut [u8; PAGE_SIZE_USIZE]) -> Result<()> {
    let offset = Self::frame_offset(n);
    self.file.read_exact_at(out, offset + FRAME_HEADER_LEN as u64)?;
    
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
        Some(frame) => { self.index.insert(page_id, frame); }
        None => { self.index.remove(&page_id); }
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
