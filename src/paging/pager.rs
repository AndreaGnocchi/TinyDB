use std::{error::Error, fmt, fs::File, io::{self, Read, Seek, Write}, path::Path};

const PAGE_SIZE: u64 = 4096;
const PAGE_SIZE_USIZE: usize = PAGE_SIZE as usize;

const HEADER_MAGIC: &[u8; 8] = b"TINYDB00";
const HEADER_VERSION: u32 = 1;
const HEADER_LEN: usize = 8 + 4 + 4 + 8 + 8 + 8; // 40 bytes
const NO_PAGE: u64 = 0;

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
    let catalog_root  = u64::from_le_bytes(buf[16..24].try_into().unwrap());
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

#[allow(dead_code)]
pub struct Pager {
  pub fd: File,
  pub file_len: u64,
  pub header: DbHeader,
}

#[allow(dead_code)]
#[derive(Debug)]
pub enum PagerError {
  Io(io::Error),
  PageOutOfBounds { page_id: u64, page_count: u64 },
  InvalidPageSize { file_len: u64, page_size: u64 },
  CorruptHeader,
  ReservedPageZero,
  CorruptFreelist { page_id: u64 },
  DoubleFree { page_id: u64 }
}

impl fmt::Display for PagerError {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    match self {
      PagerError::Io(error) => write!(f, "I/O error: {error}"),
      PagerError::PageOutOfBounds { page_id, page_count } => {
        write!(f, "page {page_id} out of bounds (total pages: {page_count})")
      }
      PagerError::InvalidPageSize { file_len, page_size } => {
        write!(f, "file length {file_len} is not a multiple of page size {page_size}")
      }
      PagerError::CorruptHeader => write!(f, "corrupt pager header"),
      PagerError::ReservedPageZero => write!(f, "page 0 is reserved"),
      PagerError::CorruptFreelist { page_id } => {
        write!(f, "corrupt freelist: bad page id {page_id}")
      }
      PagerError::DoubleFree { page_id } => {
        write!(f, "double free: page {page_id} is already in freelist")
      }
    }
  }  
}
impl Error for PagerError {
  fn source(&self) -> Option<&(dyn Error + 'static)> {
    match self {
      PagerError::Io(err) => Some(err),
      _ => None,
    }
  }
}

impl From<io::Error> for PagerError {
  fn from(err: io::Error) -> Self {
    Self::Io(err)
  }
}

#[allow(dead_code)]
pub type Result<T> = std::result::Result<T, PagerError>;

#[allow(dead_code)]
impl Pager {
  pub fn open<P: AsRef<Path>>(path: P) -> Result<Self> {
    let mut fd = File::options()
      .read(true)
      .write(true)
      .create(true)
      .open(path)?;
    
    let file_len = fd.metadata()?.len();
    if file_len % PAGE_SIZE != 0 {
      return Err(PagerError::InvalidPageSize{
        file_len, page_size: PAGE_SIZE
      });
    }

    if file_len == 0 {
      let header = DbHeader::new(1);
      let mut page0 = [0u8; PAGE_SIZE_USIZE];
      page0[..HEADER_LEN].copy_from_slice(&header.to_bytes());

      fd.seek(io::SeekFrom::Start(0))?;
      fd.write_all(&page0)?;
      
      return Ok(Self {
        fd,
        file_len: PAGE_SIZE,
        header,
      });
    }

    let mut raw_header = [0u8; HEADER_LEN];
    fd.seek(io::SeekFrom::Start(0))?;
    fd.read_exact(&mut raw_header)?;

    let header = DbHeader::from_bytes(&raw_header)?;
    let actual_pages = file_len.div_ceil(PAGE_SIZE);

    // NOTE: a crash between extending the file and rewriting the header leaves
    // page_count != actual_pages, and we reject the file here. This window is
    // covered later by the WAL: the file and header only change together at
    // checkpoint, and recovery replays committed frames before this check runs.
    if header.page_count != actual_pages {
      return Err(PagerError::CorruptHeader);
    }
    
    Ok(Self { fd, file_len, header })
  }

  pub fn num_pages(&self) -> u64 {
    self.file_len.div_ceil(PAGE_SIZE)
  }

  fn check_page_id(&self, page_id: u64) -> Result<()> {
    let page_count = self.num_pages();
    if page_id >= page_count {
      return Err(PagerError::PageOutOfBounds{ page_id, page_count });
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
    
    self.fd.seek(io::SeekFrom::Start(offset))?;
    self.fd.read_exact(buf)?;
    
    Ok(())
  }

  pub fn write_page(&mut self, page_id: u64, buf: &[u8; PAGE_SIZE_USIZE]) -> Result<()> {
    if page_id == 0 {
      return Err(PagerError::ReservedPageZero);
    }
    let offset = self.page_offset(page_id)?;
    
    self.fd.seek(io::SeekFrom::Start(offset))?;
    self.fd.write_all(buf)?;
    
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
    if next != NO_PAGE && next >= count {
      return Err(PagerError::CorruptFreelist { page_id: next });
    }
    
    self.header.freelist_head = next;
    if let Err(e) = self.write_header() {
      self.header.freelist_head = head;
      return Err(e);
    }
    
    self.write_page(head, &[0u8; PAGE_SIZE_USIZE])?;
    return Ok(head);
  }
   
   let page_id = self.header.page_count;
   let old_len = self.file_len;
   let new_len = page_id
     .checked_add(1)
     .and_then(|n| n.checked_mul(PAGE_SIZE))
     .ok_or(PagerError::PageOutOfBounds { page_id, page_count: page_id })?;
   
   self.fd.set_len(new_len)?;
   self.file_len = new_len;
  self.header.page_count += 1;
   
   if let Err(e) = self.write_header() {
    self.header.page_count -= 1;
    self.file_len = old_len;
    let _ = self.fd.set_len(old_len);
    return Err(e);
  }
   
   Ok(page_id)
 }
  
  pub fn sync(&self) -> Result<()> {
    self.fd.sync_all()?;
    
    Ok(())
  }

  pub fn header(&self) -> &DbHeader {
    &self.header
  }

  pub fn write_header(&mut self) -> Result<()> {
    let actual_pages = self.num_pages();
    if self.header.page_count != actual_pages {
      return Err(PagerError::CorruptHeader);
    }
    self.header.validate()?;
    
    self.fd.seek(io::SeekFrom::Start(0))?;
    self.fd.write_all(&self.header.to_bytes())?;
    
    Ok(())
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
    self.write_page(page_id, &buf)?;

    self.header.freelist_head = page_id;
    if let Err(e) = self.write_header() {
      self.header.freelist_head = old_head;
      return Err(e);
    }
    
    Ok(())
  }
}
