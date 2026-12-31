//! Validate framing before SQLite recovery, which treats an invalid header or
//! frame as the end of a recoverable log. The page contents still go through
//! SQLite's normal recovery and database validation.
use super::{Error, Result};
use std::fs::File;
use std::io::{self, BufReader, Read};
use std::os::unix::fs::FileExt;
use std::time::Instant;

struct PositionalReader<'a> {
    file: &'a File,
    offset: u64,
    remaining: u64,
}

impl<'a> PositionalReader<'a> {
    fn new(file: &'a File, len: u64) -> Self {
        Self {
            file,
            offset: 0,
            remaining: len,
        }
    }
}

impl Read for PositionalReader<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.remaining == 0 || buf.is_empty() {
            return Ok(0);
        }
        let limit = usize::try_from(self.remaining).unwrap_or(usize::MAX);
        let max_len = buf.len().min(limit);
        let n = self.file.read_at(&mut buf[..max_len], self.offset)?;
        self.offset = self.offset.saturating_add(n as u64);
        self.remaining -= n as u64;
        Ok(n)
    }
}

pub(super) const MAX_DATABASE_BYTES: i64 = 1024 * 1024 * 1024;
pub(super) const SHM_HEADER_BYTES: usize = 96;
const MAX_WAL_BYTES: i64 = 256 * 1024 * 1024;
const HEADER_BYTES: usize = 32;
const FRAME_HEADER_BYTES: usize = 24;
const WAL_MAGIC: u32 = 0x377f0682;
const WAL_VERSION: u32 = 3_007_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct PublishedWalIndex {
    pub(super) big_endian: bool,
    pub(super) page_size: u32,
    pub(super) mx_frame: u32,
    pub(super) db_pages: u32,
    pub(super) frame_checksum: [u32; 2],
    pub(super) salt: [u8; 8],
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum WalIndexHeader {
    Incomplete,
    Published(PublishedWalIndex),
}

/// Parse the two mirrored 48-byte `WalIndexHdr` copies at bytes `0..96` of `-shm`.
/// Returns `Incomplete` when a live writer is mid-initialization or mid-publication
/// (header copies differ or `isInit == 0`), and `Err(Error::Unrecognized)` when both
/// copies match yet violate SQLite's WAL-index format or checksum.
pub(super) fn parse_wal_index_header(bytes: &[u8]) -> Result<WalIndexHeader> {
    if bytes.len() < SHM_HEADER_BYTES {
        return Ok(WalIndexHeader::Incomplete);
    }
    let h1 = &bytes[..48];
    let h2 = &bytes[48..96];
    if h1 != h2 {
        return Ok(WalIndexHeader::Incomplete);
    }
    match h1[12] {
        0 => return Ok(WalIndexHeader::Incomplete),
        1 => {}
        _ => return Err(Error::Unrecognized),
    }
    if ne_word(&h1[0..4]) != WAL_VERSION {
        return Err(Error::Unrecognized);
    }
    let big_endian = match h1[13] {
        0 => false,
        1 => true,
        _ => return Err(Error::Unrecognized),
    };
    let expected = native_checksum(&h1[..40]);
    if expected[0] != ne_word(&h1[40..44]) || expected[1] != ne_word(&h1[44..48]) {
        return Err(Error::Unrecognized);
    }
    let raw_page_size = u16::from_ne_bytes([h1[14], h1[15]]);
    let page_size = if raw_page_size == 1 {
        65_536
    } else {
        u32::from(raw_page_size)
    };
    let mx_frame = ne_word(&h1[16..20]);
    let db_pages = ne_word(&h1[20..24]);
    let frame_checksum = [ne_word(&h1[24..28]), ne_word(&h1[28..32])];
    let salt: [u8; 8] = h1[32..40].try_into().expect("eight-byte WAL salt");
    Ok(WalIndexHeader::Published(PublishedWalIndex {
        big_endian,
        page_size,
        mx_frame,
        db_pages,
        frame_checksum,
        salt,
    }))
}

pub(super) fn validate_published_empty(
    page_size: u32,
    published: &PublishedWalIndex,
    db_bytes_len: usize,
) -> Result<()> {
    if published.mx_frame != 0 {
        return Err(Error::Unrecognized);
    }
    if published.page_size != 0 && published.page_size != page_size {
        return Err(Error::Unrecognized);
    }
    if published.db_pages != 0 {
        let expected_len = (published.db_pages as usize)
            .checked_mul(page_size as usize)
            .ok_or(Error::Unrecognized)?;
        if expected_len != db_bytes_len {
            return Err(Error::Unrecognized);
        }
    }
    Ok(())
}

/// Overlay ONLY frames `1..=published.mx_frame` from `-wal` onto `db_bytes` strictly
/// according to the live `-shm` WAL-index header. Unpublished frames past `mx_frame`
/// are never read or applied.
pub(super) fn validate_and_apply_published(
    wal: &File,
    len: i64,
    page_size: u32,
    published: &PublishedWalIndex,
    deadline: Instant,
    db_bytes: &mut Vec<u8>,
) -> Result<()> {
    if published.mx_frame == 0 {
        return validate_published_empty(page_size, published, db_bytes.len());
    }
    if published.page_size != page_size
        || published.db_pages == 0
        || i64::from(published.db_pages) * i64::from(page_size) > MAX_DATABASE_BYTES
        || !(HEADER_BYTES as i64..=MAX_WAL_BYTES).contains(&len)
        || !(512..=65536).contains(&page_size)
        || !page_size.is_power_of_two()
    {
        return Err(Error::Unrecognized);
    }
    let page_len = page_size as usize;
    let frame_len = FRAME_HEADER_BYTES + page_len;
    let available_frames = (len as usize - HEADER_BYTES) / frame_len;
    if available_frames < published.mx_frame as usize {
        return Err(Error::Unrecognized);
    }

    let mut reader = BufReader::with_capacity(64 * 1024, PositionalReader::new(wal, len as u64));
    let mut header = [0u8; HEADER_BYTES];
    reader.read_exact(&mut header)?;
    let expected_magic = WAL_MAGIC | u32::from(published.big_endian);
    if be_word(&header[..4]) != expected_magic
        || be_word(&header[4..8]) != WAL_VERSION
        || be_word(&header[8..12]) != page_size
        || header[16..24] != published.salt
    {
        return Err(Error::Unrecognized);
    }
    let mut sum = checksum([0, 0], &header[..24], published.big_endian);
    if sum[0] != be_word(&header[24..28]) || sum[1] != be_word(&header[28..32]) {
        return Err(Error::Unrecognized);
    }

    let mut frame = vec![0u8; frame_len];
    let mut pending: Vec<(u32, Vec<u8>)> = Vec::new();
    for idx in 1..=published.mx_frame {
        if Instant::now() >= deadline {
            return Err(io::Error::new(io::ErrorKind::TimedOut, "Store WAL admission").into());
        }
        reader.read_exact(&mut frame)?;
        let page = be_word(&frame[..4]);
        let db_pages = be_word(&frame[4..8]);
        if page == 0 || frame[8..16] != published.salt {
            return Err(Error::Unrecognized);
        }
        let next = checksum(sum, &frame[..8], published.big_endian);
        sum = checksum(next, &frame[FRAME_HEADER_BYTES..], published.big_endian);
        if sum[0] != be_word(&frame[16..20]) || sum[1] != be_word(&frame[20..24]) {
            return Err(Error::Unrecognized);
        }
        pending.push((page, frame[FRAME_HEADER_BYTES..].to_vec()));
        if db_pages != 0 {
            if i64::from(db_pages) * i64::from(page_size) > MAX_DATABASE_BYTES {
                return Err(Error::Unrecognized);
            }
            let target_len = (db_pages as usize)
                .checked_mul(page_len)
                .ok_or(Error::Unrecognized)?;
            db_bytes.resize(target_len, 0);
            for (pno, page_data) in pending.drain(..) {
                if pno >= 1 && pno <= db_pages {
                    let start = (pno as usize - 1) * page_len;
                    db_bytes[start..start + page_len].copy_from_slice(&page_data);
                }
            }
        }
        if idx == published.mx_frame
            && (db_pages != published.db_pages
                || !pending.is_empty()
                || sum != published.frame_checksum)
        {
            return Err(Error::Unrecognized);
        }
    }
    Ok(())
}

pub(super) fn validate(wal: &File, len: i64, page_size: u32, deadline: Instant) -> Result<()> {
    scan(wal, len, page_size, deadline, None)
}

/// Validate WAL framing identically to [`validate`] and overlay all valid committed
/// transactions onto `db_bytes` in memory so read-only inspection never opens a writable
/// SQLite database or runs a write transaction.
pub(super) fn validate_and_apply(
    wal: &File,
    len: i64,
    page_size: u32,
    deadline: Instant,
    db_bytes: &mut Vec<u8>,
) -> Result<()> {
    scan(wal, len, page_size, deadline, Some(db_bytes))
}

fn scan(
    wal: &File,
    len: i64,
    page_size: u32,
    deadline: Instant,
    mut target: Option<&mut Vec<u8>>,
) -> Result<()> {
    if len == 0 {
        return Ok(());
    }
    if !(1..=MAX_WAL_BYTES).contains(&len)
        || !(512..=65536).contains(&page_size)
        || !page_size.is_power_of_two()
    {
        return Err(Error::Unrecognized);
    }
    let mut wal = BufReader::with_capacity(64 * 1024, PositionalReader::new(wal, len as u64));
    let mut header = [0; HEADER_BYTES];
    let header_len = (len as usize).min(HEADER_BYTES);
    wal.read_exact(&mut header[..header_len])?;

    // A crash can leave an incomplete initial header. Accept only a prefix
    // of the declared framing, including any checksum bytes that were written.
    let mut expected = [0; HEADER_BYTES];
    let magic = WAL_MAGIC | u32::from(header[3] & 1);
    expected[..4].copy_from_slice(&magic.to_be_bytes());
    expected[4..8].copy_from_slice(&WAL_VERSION.to_be_bytes());
    expected[8..12].copy_from_slice(&page_size.to_be_bytes());
    if header[..header_len.min(12)] != expected[..header_len.min(12)] {
        return Err(Error::Unrecognized);
    }
    let big_endian = magic & 1 != 0;
    let mut sum = checksum([0, 0], &header[..24], big_endian);
    expected[24..28].copy_from_slice(&sum[0].to_be_bytes());
    expected[28..32].copy_from_slice(&sum[1].to_be_bytes());
    if header_len > 24 && header[24..header_len] != expected[24..header_len] {
        return Err(Error::Unrecognized);
    }
    if header_len < HEADER_BYTES {
        return Ok(());
    }

    let generation = be_word(&header[12..16]);
    let salt = &header[16..24];
    let salt1 = be_word(&salt[..4]);
    let page_len = page_size as usize;
    let mut frame = vec![0; FRAME_HEADER_BYTES + page_len];
    let frame_count = (len as usize - HEADER_BYTES) / frame.len();
    let mut ended = false;
    let mut pending: Vec<(u32, Vec<u8>)> = Vec::new();
    for _ in 0..frame_count {
        if Instant::now() >= deadline {
            return Err(io::Error::new(io::ErrorKind::TimedOut, "Store WAL admission").into());
        }
        wal.read_exact(&mut frame)?;
        let page = be_word(&frame[..4]);
        let db_pages = be_word(&frame[4..8]);
        if &frame[8..16] != salt {
            // SQLite can reuse the WAL without truncating old frames.
            // The first salt increments with each checkpoint generation.
            let age = salt1.wrapping_sub(be_word(&frame[8..12]));
            if age == 0 || age > generation {
                return Err(Error::Unrecognized);
            }
            ended = true;
            continue;
        }
        if !ended {
            let next = checksum(sum, &frame[..8], big_endian);
            sum = checksum(next, &frame[FRAME_HEADER_BYTES..], big_endian);
            ended =
                page == 0 || sum[0] != be_word(&frame[16..20]) || sum[1] != be_word(&frame[20..24]);
        }
        // Uncommitted frames may have been spilled, rolled back, or torn.
        // Refuse a full current-generation commit behind a broken chain.
        if db_pages != 0
            && (ended || i64::from(db_pages) * i64::from(page_size) > MAX_DATABASE_BYTES)
        {
            return Err(Error::Unrecognized);
        }
        if !ended && let Some(db_bytes) = target.as_deref_mut() {
            pending.push((page, frame[FRAME_HEADER_BYTES..].to_vec()));
            if db_pages != 0 {
                let target_len = (db_pages as usize)
                    .checked_mul(page_len)
                    .ok_or(Error::Unrecognized)?;
                db_bytes.resize(target_len, 0);
                for (pno, page_data) in pending.drain(..) {
                    if pno >= 1 && pno <= db_pages {
                        let start = (pno as usize - 1) * page_len;
                        db_bytes[start..start + page_len].copy_from_slice(&page_data);
                    }
                }
            }
        }
    }
    Ok(())
}

fn be_word(bytes: &[u8]) -> u32 {
    u32::from_be_bytes(bytes.try_into().expect("four-byte WAL word"))
}

fn ne_word(bytes: &[u8]) -> u32 {
    u32::from_ne_bytes(bytes.try_into().expect("four-byte native WAL-index word"))
}

fn native_checksum(bytes: &[u8]) -> [u32; 2] {
    let mut sum = [0u32; 2];
    for pair in bytes.chunks_exact(8) {
        let left = ne_word(&pair[..4]);
        let right = ne_word(&pair[4..]);
        sum[0] = sum[0].wrapping_add(left).wrapping_add(sum[1]);
        sum[1] = sum[1].wrapping_add(right).wrapping_add(sum[0]);
    }
    sum
}

fn checksum(mut sum: [u32; 2], bytes: &[u8], big_endian: bool) -> [u32; 2] {
    let word = if big_endian {
        u32::from_be_bytes
    } else {
        u32::from_le_bytes
    };
    for pair in bytes.chunks_exact(8) {
        let left = word(pair[..4].try_into().expect("four-byte WAL word"));
        let right = word(pair[4..].try_into().expect("four-byte WAL word"));
        sum[0] = sum[0].wrapping_add(left).wrapping_add(sum[1]);
        sum[1] = sum[1].wrapping_add(right).wrapping_add(sum[0]);
    }
    sum
}
